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
use crate::input::ProtectedInputPolicy;
use crate::{BuildOptions, Error, GenerationOptions, ShowcaseBuildOptions, build_with_options};

mod output;

use output::{GenerationDirectory, OutputSession};

/// Configuration for a blocking local preview service.
#[derive(Debug, Clone)]
pub struct ServeOptions {
    target: ServeTarget,
    generation: GenerationOptions,
    address: SocketAddr,
    assets: Option<PathBuf>,
    watch: bool,
}

#[derive(Debug, Clone)]
enum ServeTarget {
    Project(BuildOptions),
    Showcase(ShowcaseBuildOptions),
}

impl ServeOptions {
    /// Create preview options from the same build inputs used by [`crate::build`].
    pub fn new(build: BuildOptions) -> Self {
        Self {
            target: ServeTarget::Project(build),
            generation: GenerationOptions::default(),
            address: SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 8000),
            assets: None,
            watch: true,
        }
    }

    /// Create preview options that compose and serve every owner in a showcase manifest.
    pub fn for_showcase(showcase: ShowcaseBuildOptions) -> Self {
        Self {
            target: ServeTarget::Showcase(showcase.clone()),
            generation: showcase.generation_options().clone(),
            address: SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 8000),
            assets: None,
            watch: true,
        }
    }

    /// Set generation options used for each build.
    pub fn with_generation_options(mut self, generation: GenerationOptions) -> Self {
        self.generation = generation.clone();
        if let ServeTarget::Showcase(showcase) = &mut self.target {
            *showcase = showcase.clone().with_generation_options(generation);
        }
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

    fn output_path(&self) -> &Path {
        match &self.target {
            ServeTarget::Project(build) => &build.output,
            ServeTarget::Showcase(showcase) => showcase.output(),
        }
    }

    fn base_path(&self) -> &str {
        match &self.target {
            ServeTarget::Project(build) => &build.base_path,
            ServeTarget::Showcase(showcase) => showcase.base_path(),
        }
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
    canonical_root: PathBuf,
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
    if control.is_cancelled() {
        return Ok(());
    }
    let output_root = output::resolve_prospective(options.output_path())?;
    let protected_inputs =
        ProtectedInputPolicy::from_output_root(output_root, options.assets.as_deref())?;
    if matches!(&options.target, ServeTarget::Showcase(_)) {
        if options.assets.is_some() {
            return Err(Error::Invalid(
                "external preview assets are not supported for composed showcases".into(),
            ));
        }
        if options.generation.showcase_selection().is_some() {
            return Err(Error::Invalid(
                "composed showcase preview supplies member context internally".into(),
            ));
        }
    }
    let mut output = match &options.target {
        ServeTarget::Project(build) => OutputSession::open(
            Some(build),
            None,
            options.assets.as_deref(),
            &options.generation,
            &protected_inputs,
        )?,
        ServeTarget::Showcase(showcase) => OutputSession::open(
            None,
            Some(showcase),
            options.assets.as_deref(),
            &options.generation,
            &protected_inputs,
        )?,
    };
    let (event_tx, event_rx) = mpsc::sync_channel(256);
    let dirty_overflow = Arc::new(AtomicBool::new(false));
    let watcher_error = Arc::new(Mutex::new(None::<Arc<notify::Error>>));
    let callback_cwd = std::env::current_dir()
        .map_err(|error| Error::Invalid(format!("failed to resolve current directory: {error}")))?;
    let ignored_output = protected_inputs.output_root().to_path_buf();
    let (mut watcher, mut declarations, mut registered_watches) = if options.watch {
        let callback_tx = event_tx.clone();
        let callback_overflow = dirty_overflow.clone();
        let callback_error = watcher_error.clone();
        let callback_output = ignored_output.clone();
        let callback_cwd = callback_cwd.clone();
        let mut watcher = RecommendedWatcher::new(
            move |event: notify::Result<notify::Event>| match event {
                Ok(event) if event_should_enqueue(&event, &callback_output, &callback_cwd) => {
                    let message = if event.need_rescan() {
                        WatchMessage::Rescan
                    } else {
                        WatchMessage::Event(event)
                    };
                    if callback_tx.try_send(message).is_err() {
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
        let graph = register_preview_inputs(options, &protected_inputs)?;
        let registered = apply_watches(&mut watcher, &graph.watch_dirs, &BTreeMap::new())?;
        (Some(watcher), graph, registered)
    } else {
        (None, InputGraph::default(), BTreeMap::new())
    };

    let mut initial_follow_up = false;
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

    let first_attempt = if options.watch {
        let current = refresh_preview_inputs(options, &declarations.latest, &protected_inputs)?;
        if control.is_cancelled() {
            return Ok(());
        }
        if let Some(native) = watcher.as_mut() {
            registered_watches = apply_watches(native, &current.watch_dirs, &registered_watches)?;
        }
        if control.is_cancelled() {
            return Ok(());
        }
        declarations = current.clone();
        current
    } else {
        declarations.clone()
    };
    if control.is_cancelled() {
        return Ok(());
    }
    let first_directory = output.create_generation()?;
    if control.is_cancelled() {
        output.prune(&BTreeSet::new())?;
        return Ok(());
    }
    let first_result = build_generation_in(options, &first_directory, &protected_inputs);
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
        let after_initial =
            refresh_preview_inputs(options, &first_attempt.latest, &protected_inputs)?;
        if control.is_cancelled() {
            output.prune(&BTreeSet::new())?;
            return Ok(());
        }
        if measurement_changed(&first_attempt, &after_initial) {
            initial_follow_up = true;
        }
        if let Some(native) = watcher.as_mut() {
            registered_watches =
                apply_watches(native, &after_initial.watch_dirs, &registered_watches)?;
        }
        if control.is_cancelled() {
            output.prune(&BTreeSet::new())?;
            return Ok(());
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
    if control.is_cancelled() {
        return Ok(());
    }
    output.prune(&BTreeSet::new())?;
    if control.is_cancelled() {
        return Ok(());
    }

    let first_arc = Arc::new(first);
    let first_site_root = first_arc.root.clone();
    let first_route = first_arc.entry_route.clone();
    let published = Arc::new(RwLock::new(first_arc.clone()));
    let mut generations = vec![Arc::downgrade(&first_arc)];
    drop(first_arc);
    let http_published = published.clone();
    let http_cancel = control.clone();
    let (http_error_tx, http_error_rx) = mpsc::channel();
    let http_base = options.base_path().to_owned();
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
    if control.is_cancelled() {
        return lifetime.shutdown();
    }
    let root_url = public_url(address, options.base_path(), &first_route);
    if control.is_cancelled() {
        return lifetime.shutdown();
    }
    on_event(PreviewEvent::Ready {
        url: root_url,
        address,
        site_root: first_site_root,
    });

    let primary = preview_loop(PreviewLoop {
        options,
        control,
        protected_inputs: &protected_inputs,
        published: &published,
        lifetime: &mut lifetime,
        declarations: &mut declarations,
        generations: &mut generations,
        event_rx,
        dirty_overflow,
        initial_follow_up,
        initial_good: first_attempt.latest,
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
    protected_inputs: &'a ProtectedInputPolicy,
    published: &'a Arc<RwLock<Arc<PublishedGeneration>>>,
    lifetime: &'a mut ServiceLifetime,
    declarations: &'a mut InputGraph,
    generations: &'a mut Vec<std::sync::Weak<PublishedGeneration>>,
    event_rx: mpsc::Receiver<WatchMessage>,
    dirty_overflow: Arc<AtomicBool>,
    initial_follow_up: bool,
    initial_good: crate::input::InputDeclarations,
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
        protected_inputs,
        published,
        lifetime,
        declarations,
        generations,
        event_rx,
        dirty_overflow,
        initial_follow_up,
        initial_good,
        watcher_error,
        http_error_rx,
        on_event,
    } = session;
    let mut last_good = initial_good;
    let mut observed = declarations.clone();
    let mut follow_up = FollowUpIntent::new(initial_follow_up);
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

        let force_reconcile = dirty_overflow.swap(false, Ordering::AcqRel);
        let mut changed = follow_up.required(false);
        if options.watch && (force_reconcile || Instant::now() >= next_reconcile) {
            let current = refresh_preview_inputs(options, &last_good, protected_inputs)?;
            if control.is_cancelled() {
                break;
            }
            changed = follow_up.required(measurement_changed(&observed, &current));
            lifetime.update_watches(&current.watch_dirs)?;
            if control.is_cancelled() {
                break;
            }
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
                        let current =
                            refresh_preview_inputs(options, &last_good, protected_inputs)?;
                        if control.is_cancelled() {
                            break;
                        }
                        changed = follow_up.required(measurement_changed(&observed, &current));
                        lifetime.update_watches(&current.watch_dirs)?;
                        if control.is_cancelled() {
                            break;
                        }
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
                    let current = refresh_preview_inputs(options, &last_good, protected_inputs)?;
                    if control.is_cancelled() {
                        break;
                    }
                    changed = follow_up.required(measurement_changed(&observed, &current));
                    lifetime.update_watches(&current.watch_dirs)?;
                    if control.is_cancelled() {
                        break;
                    }
                    *declarations = current;
                }
                Ok(WatchMessage::Rescan) => {
                    let current = refresh_preview_inputs(options, &last_good, protected_inputs)?;
                    if control.is_cancelled() {
                        break;
                    }
                    changed = follow_up.required(measurement_changed(&observed, &current));
                    lifetime.update_watches(&current.watch_dirs)?;
                    if control.is_cancelled() {
                        break;
                    }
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
                let current = refresh_preview_inputs(options, &last_good, protected_inputs)?;
                if control.is_cancelled() {
                    break;
                }
                changed = follow_up.required(measurement_changed(&observed, &current));
                lifetime.update_watches(&current.watch_dirs)?;
                if control.is_cancelled() {
                    break;
                }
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
                        let current =
                            refresh_preview_inputs(options, &last_good, protected_inputs)?;
                        if control.is_cancelled() {
                            break;
                        }
                        changed = follow_up.required(measurement_changed(&observed, &current));
                        lifetime.update_watches(&current.watch_dirs)?;
                        if control.is_cancelled() {
                            break;
                        }
                        *declarations = current;
                    } else {
                        return Err(Error::Invalid(format!(
                            "preview input watcher failed: {:?} (paths: {:?})",
                            error.kind, error.paths
                        )));
                    }
                }
                Ok(WatchMessage::Event(event)) if event_is_relevant(&event, declarations) => {
                    let current = refresh_preview_inputs(options, &last_good, protected_inputs)?;
                    if control.is_cancelled() {
                        break;
                    }
                    changed = follow_up.required(measurement_changed(&observed, &current));
                    lifetime.update_watches(&current.watch_dirs)?;
                    if control.is_cancelled() {
                        break;
                    }
                    *declarations = current;
                }
                Ok(WatchMessage::Rescan) => {
                    let current = refresh_preview_inputs(options, &last_good, protected_inputs)?;
                    if control.is_cancelled() {
                        break;
                    }
                    changed = follow_up.required(measurement_changed(&observed, &current));
                    lifetime.update_watches(&current.watch_dirs)?;
                    if control.is_cancelled() {
                        break;
                    }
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

        let attempt_graph = refresh_preview_inputs(options, &last_good, protected_inputs)?;
        if control.is_cancelled() {
            break;
        }
        changed = follow_up.required(measurement_changed(&observed, &attempt_graph));
        if !changed {
            lifetime.update_watches(&attempt_graph.watch_dirs)?;
            *declarations = attempt_graph;
            continue;
        }
        follow_up.begin_attempt();
        observed = attempt_graph.clone();
        lifetime.update_watches(&attempt_graph.watch_dirs)?;
        if control.is_cancelled() {
            break;
        }
        *declarations = attempt_graph.clone();
        let directory = lifetime
            .output
            .as_ref()
            .ok_or_else(|| Error::Invalid("preview output lease is unavailable".into()))?
            .create_generation()?;
        if control.is_cancelled() {
            lifetime
                .output
                .as_ref()
                .ok_or_else(|| Error::Invalid("preview output lease is unavailable".into()))?
                .prune(&pinned_generation_ids(generations))?;
            break;
        }
        let result = build_generation_in(options, &directory, protected_inputs);
        if control.is_cancelled() {
            lifetime
                .output
                .as_ref()
                .ok_or_else(|| Error::Invalid("preview output lease is unavailable".into()))?
                .prune(&pinned_generation_ids(generations))?;
            break;
        }
        let after_build = refresh_preview_inputs(options, &last_good, protected_inputs)?;
        let changed_during_build = measurement_changed(&attempt_graph, &after_build);
        follow_up.adopt_measurement(&mut observed, after_build.clone(), &BTreeSet::new());
        if control.is_cancelled() {
            lifetime
                .output
                .as_ref()
                .ok_or_else(|| Error::Invalid("preview output lease is unavailable".into()))?
                .prune(&pinned_generation_ids(generations))?;
            break;
        }
        match result {
            Ok(next) => {
                if control.is_cancelled() {
                    lifetime
                        .output
                        .as_ref()
                        .ok_or_else(|| {
                            Error::Invalid("preview output lease is unavailable".into())
                        })?
                        .prune(&pinned_generation_ids(generations))?;
                    break;
                }
                let stable_scope = attempt_graph.latest.union(&after_build.latest);
                let stable_keys = declaration_request_keys(&stable_scope);
                let retired = declaration_request_keys(&last_good)
                    .difference(&stable_keys)
                    .cloned()
                    .collect::<BTreeSet<_>>();
                let stabilized = materialize_input_graph(
                    protected_inputs,
                    stable_scope,
                    after_build.latest.clone(),
                )?;
                lifetime.update_watches(&stabilized.watch_dirs)?;
                if control.is_cancelled() {
                    lifetime
                        .output
                        .as_ref()
                        .ok_or_else(|| {
                            Error::Invalid("preview output lease is unavailable".into())
                        })?
                        .prune(&pinned_generation_ids(generations))?;
                    break;
                }
                follow_up.adopt_measurement(&mut observed, stabilized.clone(), &retired);
                last_good = attempt_graph.latest.clone();
                *declarations = stabilized;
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
                if control.is_cancelled() {
                    break;
                }
                let next_arc = Arc::new(next);
                if control.is_cancelled() {
                    break;
                }
                let old = {
                    let mut state = published.write().map_err(|_| {
                        Error::Invalid("preview publication state was poisoned".into())
                    })?;
                    std::mem::replace(&mut *state, next_arc.clone())
                };
                generations.push(Arc::downgrade(&old));
                if control.is_cancelled() {
                    break;
                }
                on_event(PreviewEvent::Rebuilt {
                    site_root: next_arc.root.clone(),
                });
                generations.retain(|generation| generation.strong_count() > 0);
            }
            Err(error) => {
                if control.is_cancelled() {
                    break;
                }
                lifetime
                    .output
                    .as_mut()
                    .ok_or_else(|| Error::Invalid("preview output lease is unavailable".into()))?
                    .record_failure(&directory.id)?;
                // Advance to the post-failure filesystem state so an unchanged
                // invalid author input does not trigger repeated builds.
                let latest = refresh_preview_inputs(options, &last_good, protected_inputs)?;
                follow_up.adopt_measurement(&mut observed, latest.clone(), &BTreeSet::new());
                *declarations = latest;
                lifetime.update_watches(&declarations.watch_dirs)?;
                if control.is_cancelled() {
                    break;
                }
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
        follow_up.note_build_change(changed_during_build);
        next_reconcile = Instant::now() + Duration::from_millis(200);
    }
    Ok(())
}

#[derive(Debug, Default)]
struct FollowUpIntent {
    pending: bool,
}

impl FollowUpIntent {
    fn new(pending: bool) -> Self {
        Self { pending }
    }

    fn required(&self, observation_changed: bool) -> bool {
        self.pending || observation_changed
    }

    /// Consume only when the coordinator is entering a real generation attempt.
    fn begin_attempt(&mut self) {
        self.pending = false;
    }

    fn note_build_change(&mut self, changed_during_build: bool) {
        self.pending |= changed_during_build;
    }

    /// Adopt one complete production measurement without losing a change that
    /// appeared between the prior and current baseline. The pending bit remains
    /// set until `begin_attempt` consumes it.
    fn adopt_measurement(
        &mut self,
        previous: &mut InputGraph,
        current: InputGraph,
        retired: &BTreeSet<RequestKey>,
    ) {
        let projected = project_measurements(&previous.measurements, retired);
        self.pending |= projected != current.measurements;
        *previous = current;
    }
}

fn project_measurements(
    measurements: &BTreeMap<RequestKey, RequestMeasurement>,
    retired: &BTreeSet<RequestKey>,
) -> BTreeMap<RequestKey, RequestMeasurement> {
    measurements
        .iter()
        .filter(|(key, _)| !retired.contains(*key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

fn measurement_changed(previous: &InputGraph, current: &InputGraph) -> bool {
    previous.measurements != current.measurements
}

fn declaration_request_keys(
    declarations: &crate::input::InputDeclarations,
) -> BTreeSet<RequestKey> {
    let mut keys = declarations
        .allowed
        .iter()
        .map(|path| RequestKey::Allowed(path.clone()))
        .collect::<BTreeSet<_>>();
    keys.extend(
        declarations
            .errors
            .keys()
            .map(|path| RequestKey::Allowed(path.clone())),
    );
    keys.extend(
        declarations
            .confined
            .iter()
            .map(|input| RequestKey::Confined(input.clone())),
    );
    keys.extend(
        declarations
            .asset_roots
            .iter()
            .map(|path| RequestKey::Assets(path.clone())),
    );
    keys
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
    Rescan,
    Error(Arc<notify::Error>),
}

fn build_generation_in(
    options: &ServeOptions,
    directory: &GenerationDirectory,
    protected_inputs: &ProtectedInputPolicy,
) -> Result<PublishedGeneration, Error> {
    if matches!(&options.target, ServeTarget::Showcase(_)) && options.assets.is_some() {
        return Err(Error::Invalid(
            "external preview assets are not supported for composed showcases".into(),
        ));
    }
    if let Some(assets) = &options.assets {
        protected_inputs.check_asset_root(assets)?;
    }
    let generation = options
        .generation
        .clone()
        .with_protected_inputs(protected_inputs.clone());
    let (served_dir, entry_route) = if let ServeTarget::Showcase(showcase) = &options.target {
        let showcase = showcase
            .clone()
            .with_output(directory.root.join("build"))
            .with_generation_options(generation.without_showcase());
        let report =
            crate::showcase_build::build_showcase_with_policy(&showcase, Some(protected_inputs))?;
        (report.served_dir, report.entry_route)
    } else if let ServeTarget::Project(project) = &options.target {
        let mut build = project.clone();
        build.output = directory.root.join("build");
        let report = build_with_options(&build, &generation)?;
        let entry_route = generated_entry_route(&report.source_dir)?;
        (report.served_dir, entry_route)
    } else {
        unreachable!("the preview target match is exhaustive")
    };
    if let Some(assets) = &options.assets {
        protected_inputs.check_asset_root(assets)?;
        let bound_assets = protected_inputs
            .assets_root()
            .ok_or_else(|| Error::Invalid("preview assets authority is unavailable".into()))?;
        copy_assets(
            assets,
            bound_assets,
            &served_dir,
            protected_inputs.output_root(),
            protected_inputs,
        )?;
    }
    let served_metadata =
        fs::symlink_metadata(&served_dir).map_err(|error| Error::read(&served_dir, error))?;
    if !served_metadata.is_dir() || served_metadata.file_type().is_symlink() {
        return Err(Error::Invalid(format!(
            "generated preview site root must be a real directory: {}",
            served_dir.display()
        )));
    }
    let canonical_root = served_dir
        .canonicalize()
        .map_err(|error| Error::read(&served_dir, error))?;
    Ok(PublishedGeneration {
        canonical_root,
        root: served_dir,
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

fn copy_assets(
    logical_source: &Path,
    bound_source: &Path,
    served: &Path,
    output_root: &Path,
    protected_inputs: &ProtectedInputPolicy,
) -> Result<(), Error> {
    protected_inputs.check_asset_root(logical_source)?;
    let source = bound_source;
    let meta = fs::symlink_metadata(source).map_err(|e| Error::read(source, e))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(Error::Invalid(
            "preview assets must be a real directory".into(),
        ));
    }
    output::validate_asset_output_boundary(output_root, logical_source)?;
    for entry in fs::read_dir(served).map_err(|error| Error::read(served, error))? {
        let entry = entry.map_err(|error| Error::read(served, error))?;
        let name = entry.file_name();
        if name != "assets" && name.to_string_lossy().eq_ignore_ascii_case("assets") {
            return Err(Error::Invalid(format!(
                "preview asset directory spelling collides with generated output: {}",
                entry.path().display()
            )));
        }
    }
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
        respond(
            request,
            &snapshot.root,
            &snapshot.canonical_root,
            &base_path,
        )?;
    }
    Ok(())
}

fn respond(
    request: tiny_http::Request,
    root: &Path,
    expected_root: &Path,
    base_path: &str,
) -> Result<(), String> {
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
    if !raw.starts_with('/') || raw.starts_with("//") {
        return request
            .respond(tiny_http::Response::from_string("bad request").with_status_code(400))
            .map_err(|e| e.to_string());
    }
    if !matches!(
        fs::symlink_metadata(root),
        Ok(ref metadata) if metadata.is_dir() && !metadata.file_type().is_symlink()
    ) {
        return request
            .respond(tiny_http::Response::from_string("not found").with_status_code(404))
            .map_err(|e| e.to_string());
    }
    let canonical_root = match root.canonicalize() {
        Ok(canonical) if canonical == expected_root => canonical,
        _ => {
            return request
                .respond(tiny_http::Response::from_string("not found").with_status_code(404))
                .map_err(|e| e.to_string());
        }
    };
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
    if decoded.starts_with("//") || (!site_raw.starts_with('/') && decoded.starts_with('/')) {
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
    let canonical_target = match target.canonicalize() {
        Ok(path) if path.starts_with(&canonical_root) => path,
        _ => {
            return request
                .respond(tiny_http::Response::from_string("not found").with_status_code(404))
                .map_err(|e| e.to_string());
        }
    };
    if canonical_target.is_dir() && !decoded.ends_with('/') {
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
    if decoded.ends_with('/') || canonical_target.is_dir() {
        target.push("index.html");
    }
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
    /// Fresh current logical requests from the authored project.
    latest: crate::input::InputDeclarations,
    /// Logical scope actually measured (last-good union latest).
    scope: crate::input::InputDeclarations,
    watch_dirs: BTreeMap<PathBuf, DirectoryIdentity>,
    files: BTreeSet<PathBuf>,
    no_follow: BTreeSet<PathBuf>,
    asset_roots: Vec<PathBuf>,
    measurements: BTreeMap<RequestKey, RequestMeasurement>,
    observation: Observation,
    discovery_errors: BTreeMap<PathBuf, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum RequestKey {
    Allowed(PathBuf),
    Confined(crate::input::ConfinedInput),
    Assets(PathBuf),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct RequestMeasurement {
    nodes: BTreeMap<PathBuf, NodeState>,
    errors: BTreeMap<PathBuf, String>,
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

fn register_preview_inputs(
    options: &ServeOptions,
    protected_inputs: &ProtectedInputPolicy,
) -> Result<InputGraph, Error> {
    let declarations = discover_preview_input_declarations(options, protected_inputs)?;
    materialize_input_graph(protected_inputs, declarations.clone(), declarations)
}

fn refresh_preview_inputs(
    options: &ServeOptions,
    last_good: &crate::input::InputDeclarations,
    protected_inputs: &ProtectedInputPolicy,
) -> Result<InputGraph, Error> {
    let latest = discover_preview_input_declarations(options, protected_inputs)?;
    let scope = last_good.union(&latest);
    materialize_input_graph(protected_inputs, scope, latest)
}

fn discover_preview_input_declarations(
    options: &ServeOptions,
    protected_inputs: &ProtectedInputPolicy,
) -> Result<crate::input::InputDeclarations, Error> {
    let mut declarations = match &options.target {
        ServeTarget::Project(build) => discover_input_declarations(
            build,
            options.assets.as_deref(),
            &options.generation,
            protected_inputs,
        )?,
        ServeTarget::Showcase(_) => crate::input::InputDeclarations::default(),
    };
    if let ServeTarget::Showcase(showcase) = &options.target {
        let inputs = crate::showcase::preview_manifest_inputs_with_policy(
            showcase.manifest(),
            Some(protected_inputs),
        )?;
        declarations.allowed.extend(inputs.allowed);
        declarations.confined.extend(inputs.confined);
        declarations.errors.extend(inputs.errors);
    }
    Ok(declarations)
}

#[cfg(test)]
fn refresh_inputs(
    build: &BuildOptions,
    assets: Option<&Path>,
    generation: &GenerationOptions,
    last_good: &crate::input::InputDeclarations,
    protected_inputs: &ProtectedInputPolicy,
) -> Result<InputGraph, Error> {
    let latest = discover_input_declarations(build, assets, generation, protected_inputs)?;
    let scope = last_good.union(&latest);
    materialize_input_graph(protected_inputs, scope, latest)
}

fn discover_input_declarations(
    build: &BuildOptions,
    assets: Option<&Path>,
    generation: &GenerationOptions,
    protected_inputs: &ProtectedInputPolicy,
) -> Result<crate::input::InputDeclarations, Error> {
    let config_path = absolute(&build.config)?;
    let mut declarations = crate::input::InputDeclarations::default();
    declarations.allowed.insert(config_path.clone());
    match Config::load_with_policy(&build.config, Some(protected_inputs)) {
        Ok((config, lexical_root)) => {
            for input in config
                .contracts
                .iter()
                .map(|item| &item.path)
                .chain(config.pages.iter().map(|item| &item.source))
            {
                declarations.allowed.insert(lexical_root.join(input));
            }
            if let Some(icon) = &config.brand_icon {
                declarations.confined.insert(crate::input::ConfinedInput {
                    root: lexical_root.clone(),
                    relative: icon.clone(),
                });
            }
            if let Some(pack) = &config.icon_pack {
                for (name, _) in crate::icons::PNG_FILES {
                    declarations.confined.insert(crate::input::ConfinedInput {
                        root: lexical_root.clone(),
                        relative: pack.directory.join(name),
                    });
                }
                declarations.confined.insert(crate::input::ConfinedInput {
                    root: lexical_root.clone(),
                    relative: pack.directory.join("favicon.ico"),
                });
            }
            match config
                .theme
                .preview_inputs_with_policy(&lexical_root, Some(protected_inputs))
            {
                Ok(inputs) => declarations.confined.extend(inputs),
                Err(error) => {
                    declarations
                        .errors
                        .insert(config_path.clone(), error.to_string());
                }
            }
        }
        Err(error) => {
            declarations
                .errors
                .insert(config_path.clone(), error.to_string());
        }
    }
    if let Some(showcase) = generation.preview_showcase() {
        match crate::showcase::preview_inputs_with_policy(showcase, Some(protected_inputs)) {
            Ok(inputs) => {
                declarations.allowed.extend(inputs.allowed);
                declarations.confined.extend(inputs.confined);
                declarations.errors.extend(inputs.errors);
            }
            Err(error) => {
                declarations
                    .errors
                    .insert(showcase.manifest.clone(), error.to_string());
                declarations.allowed.insert(showcase.manifest.clone());
            }
        }
    }
    if let Some(assets) = assets {
        declarations.asset_roots.insert(absolute(assets)?);
    }
    Ok(declarations)
}

fn materialize_input_graph(
    protected_inputs: &ProtectedInputPolicy,
    scope: crate::input::InputDeclarations,
    latest: crate::input::InputDeclarations,
) -> Result<InputGraph, Error> {
    let scope = normalize_declarations(scope)?;
    let latest = normalize_declarations(latest)?;
    let current_errors = latest.errors.clone();
    let mut graph = InputGraph {
        scope: scope.clone(),
        latest,
        ..InputGraph::default()
    };
    let mut hash_cache = BTreeMap::new();
    let mut errors_by_owner = current_errors;
    let mut allowed_paths = scope.allowed.clone();
    allowed_paths.extend(errors_by_owner.keys().cloned());
    for path in allowed_paths {
        let mut contribution = InputGraph::default();
        let errors = errors_by_owner
            .remove(&path)
            .map(|error| BTreeMap::from([(path.clone(), error)]))
            .unwrap_or_default();
        contribution.discovery_errors.extend(errors.clone());
        if let Err(error) = protected_inputs.check_allowed(&path, "preview input") {
            contribution
                .discovery_errors
                .insert(path.clone(), error.to_string());
            if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
                contribution.files.insert(path.clone());
                contribution.no_follow.insert(path.clone());
                add_trusted_parent_watch(&mut contribution, &path);
            }
        } else {
            add_declared_path(&mut contribution, &path)?;
        }
        merge_request_contribution(
            &mut graph,
            RequestKey::Allowed(path),
            contribution,
            errors,
            &mut hash_cache,
        );
    }
    for normalized in &scope.confined {
        let mut contribution = InputGraph::default();
        if let Err(error) = protected_inputs.check_confined(
            &normalized.root,
            &normalized.relative,
            "confined preview input",
        ) {
            let path = normalized.root.join(&normalized.relative);
            contribution
                .discovery_errors
                .insert(path, error.to_string());
            add_rejected_confined_root(&mut contribution, protected_inputs, &normalized.root);
        } else {
            add_confined_declared_path(&mut contribution, &normalized.root, &normalized.relative)?;
        }
        merge_request_contribution(
            &mut graph,
            RequestKey::Confined(normalized.clone()),
            contribution,
            BTreeMap::new(),
            &mut hash_cache,
        );
    }
    for root in &scope.asset_roots {
        let mut contribution = InputGraph::default();
        contribution.asset_roots.push(root.clone());
        match protected_inputs.check_asset_root(root) {
            Ok(()) => match fs::symlink_metadata(root) {
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                    match output::validate_asset_output_boundary(
                        protected_inputs.output_root(),
                        root,
                    ) {
                        Ok(()) => collect_asset_tree(&mut contribution, root),
                        Err(error) => {
                            contribution
                                .discovery_errors
                                .insert(root.clone(), error.to_string());
                            add_trusted_parent_watch(&mut contribution, root);
                        }
                    }
                }
                _ => {
                    contribution.discovery_errors.insert(
                        root.clone(),
                        "preview assets must remain a real directory".into(),
                    );
                    let anchor = protected_inputs
                        .rejected_asset_anchor(root)
                        .unwrap_or_else(|_| root.clone());
                    add_opaque_asset_root(&mut contribution, &anchor);
                }
            },
            Err(error) => {
                contribution
                    .discovery_errors
                    .insert(root.clone(), error.to_string());
                let anchor = protected_inputs
                    .rejected_asset_anchor(root)
                    .unwrap_or_else(|_| root.clone());
                add_opaque_asset_root(&mut contribution, &anchor);
            }
        }
        merge_request_contribution(
            &mut graph,
            RequestKey::Assets(root.clone()),
            contribution,
            BTreeMap::new(),
            &mut hash_cache,
        );
    }
    graph.observation = Observation {
        nodes: graph
            .measurements
            .values()
            .flat_map(|measurement| {
                measurement
                    .nodes
                    .iter()
                    .map(|(path, node)| (path.clone(), node.clone()))
            })
            .collect(),
        discovery_errors: BTreeMap::new(),
    };
    graph.observation.discovery_errors = graph.discovery_errors.clone();
    Ok(graph)
}

fn normalize_declarations(
    declarations: crate::input::InputDeclarations,
) -> Result<crate::input::InputDeclarations, Error> {
    Ok(crate::input::InputDeclarations {
        allowed: declarations
            .allowed
            .iter()
            .map(|path| absolute(path))
            .collect::<Result<_, _>>()?,
        confined: declarations
            .confined
            .iter()
            .map(|input| {
                Ok(crate::input::ConfinedInput {
                    root: absolute(&input.root)?,
                    relative: input.relative.clone(),
                })
            })
            .collect::<Result<_, Error>>()?,
        asset_roots: declarations
            .asset_roots
            .iter()
            .map(|path| absolute(path))
            .collect::<Result<_, _>>()?,
        errors: declarations
            .errors
            .iter()
            .map(|(path, error)| Ok((absolute(path)?, error.clone())))
            .collect::<Result<_, Error>>()?,
    })
}

fn merge_request_contribution(
    graph: &mut InputGraph,
    key: RequestKey,
    mut contribution: InputGraph,
    mut errors: BTreeMap<PathBuf, String>,
    hash_cache: &mut BTreeMap<PathBuf, Result<[u8; 32], String>>,
) {
    errors.extend(contribution.discovery_errors.clone());
    let observed = observe_graph_with_no_follow_cached(
        &contribution.files,
        &contribution.no_follow,
        hash_cache,
    );
    let measurement = RequestMeasurement {
        nodes: observed.nodes,
        errors,
    };
    graph.watch_dirs.append(&mut contribution.watch_dirs);
    graph.files.append(&mut contribution.files);
    graph.no_follow.append(&mut contribution.no_follow);
    graph.asset_roots.append(&mut contribution.asset_roots);
    graph
        .discovery_errors
        .append(&mut contribution.discovery_errors);
    graph.measurements.insert(key, measurement);
}

/// A changed assets authority is observed only as an opaque lexical link/root.
/// Its referent is neither traversed nor watched; the stable real lexical
/// parent remains watched so restoring the original binding is recoverable.
fn add_opaque_asset_root(graph: &mut InputGraph, root: &Path) {
    graph.files.insert(root.to_path_buf());
    graph.no_follow.insert(root.to_path_buf());
    add_safe_lexical_parent_watch(graph, root);
}

fn add_safe_lexical_parent_watch(graph: &mut InputGraph, path: &Path) {
    let Some(mut candidate) = path.parent().map(Path::to_path_buf) else {
        return;
    };
    loop {
        match fs::symlink_metadata(&candidate) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                add_watch_directory(graph, &candidate);
                return;
            }
            _ => {}
        }
        if !candidate.pop() {
            return;
        }
    }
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

/// Retain only the lexical link and its trusted parent when a confined root
/// currently resolves into managed output. Never observe the rejected target.
fn add_rejected_confined_root(
    graph: &mut InputGraph,
    protected_inputs: &ProtectedInputPolicy,
    root: &Path,
) {
    let Ok(root) = absolute(root) else {
        return;
    };
    if root.starts_with(protected_inputs.output_root()) {
        return;
    }
    let mut prefix = PathBuf::new();
    for component in root.components() {
        prefix.push(component.as_os_str());
        let Ok(metadata) = fs::symlink_metadata(&prefix) else {
            continue;
        };
        if !metadata.file_type().is_symlink() {
            continue;
        }
        let Ok(physical) = crate::input::resolve_prospective(&prefix) else {
            continue;
        };
        if physical.starts_with(protected_inputs.output_root()) {
            graph.files.insert(prefix.clone());
            graph.no_follow.insert(prefix.clone());
            add_safe_lexical_parent_watch(graph, &prefix);
            return;
        }
    }
}

fn add_confined_declared_path(
    graph: &mut InputGraph,
    root: &Path,
    relative: &Path,
) -> Result<(), Error> {
    let mut prefix = absolute(root)?;
    match fs::metadata(&prefix) {
        Ok(metadata) if metadata.is_dir() => {
            // The root is trusted, so directory aliases are allowed. Observe
            // the authored spelling and link chain, then watch the physical
            // directory whose children are actually read.
            add_declared_path(graph, &prefix)?;
            add_watch_directory(graph, &prefix);
        }
        Ok(_) => {
            // A non-directory root is a repairable structural blocker. Keep a
            // symlink root opaque so its referent is never hashed as a file.
            if let Some(parent) = prefix.parent() {
                add_declared_path(graph, parent)?;
            }
            graph.files.insert(prefix.clone());
            graph.no_follow.insert(prefix.clone());
            graph.discovery_errors.insert(
                prefix.clone(),
                "confined input root must remain a directory".into(),
            );
            add_safe_lexical_parent_watch(graph, &prefix);
            return Ok(());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Missing roots (including dangling aliases) stay opaque and
            // recover through the logical parent or any existing alias
            // ancestors recorded by add_declared_path.
            add_declared_path(graph, &prefix)?;
            graph.files.insert(prefix.clone());
            graph.no_follow.insert(prefix.clone());
            graph
                .discovery_errors
                .insert(prefix.clone(), "confined input root is unavailable".into());
            add_safe_lexical_parent_watch(graph, &prefix);
            return Ok(());
        }
        Err(error) => {
            if let Some(parent) = prefix.parent() {
                add_declared_path(graph, parent)?;
            }
            graph.files.insert(prefix.clone());
            graph.no_follow.insert(prefix.clone());
            graph
                .discovery_errors
                .insert(prefix.clone(), error.kind().to_string());
            add_safe_lexical_parent_watch(graph, &prefix);
            return Ok(());
        }
    }
    let components = relative.components().collect::<Vec<_>>();
    for (index, component) in components.iter().enumerate() {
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
                record_confined_blocker(
                    graph,
                    &prefix,
                    "confined input paths cannot traverse symbolic links",
                );
                return Ok(());
            }
            Ok(metadata) if metadata.is_dir() => {
                if index + 1 == components.len() {
                    record_confined_blocker(
                        graph,
                        &prefix,
                        "confined input must end at a regular file",
                    );
                    return Ok(());
                }
                add_watch_directory(graph, &prefix);
            }
            Ok(metadata) if metadata.is_file() => {
                if index + 1 < components.len() {
                    record_confined_blocker(
                        graph,
                        &prefix,
                        "confined input has a non-directory path component",
                    );
                    return Ok(());
                }
            }
            Ok(_) => {
                record_confined_blocker(graph, &prefix, "confined input must be a regular file");
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                add_watch_parent(graph, &prefix);
                return Ok(());
            }
            Err(error) => {
                graph
                    .discovery_errors
                    .insert(prefix.clone(), error.kind().to_string());
                graph.no_follow.insert(prefix.clone());
                add_safe_lexical_parent_watch(graph, &prefix);
                return Ok(());
            }
        }
    }
    add_watch_parent(graph, &prefix);
    Ok(())
}

fn record_confined_blocker(graph: &mut InputGraph, path: &Path, message: &str) {
    graph.no_follow.insert(path.to_path_buf());
    graph
        .discovery_errors
        .insert(path.to_path_buf(), message.to_owned());
    add_safe_lexical_parent_watch(graph, path);
}

/// Arm the nearest trusted lexical ancestor without ever following `path`.
fn add_trusted_parent_watch(graph: &mut InputGraph, path: &Path) {
    let Some(parent) = path.parent() else {
        return;
    };
    add_watch_parent(graph, parent);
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
    let Some(identity) = directory_identity(path) else {
        return;
    };
    graph
        .watch_dirs
        .insert(identity.canonical.clone(), identity);
}

fn collect_asset_tree(graph: &mut InputGraph, root: &Path) {
    graph.files.insert(root.to_path_buf());
    let metadata = match fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(error) => {
            graph
                .discovery_errors
                .insert(root.to_path_buf(), error.kind().to_string());
            add_trusted_parent_watch(graph, root);
            return;
        }
    };
    if metadata.file_type().is_symlink() {
        graph.no_follow.insert(root.to_path_buf());
        graph
            .discovery_errors
            .insert(root.to_path_buf(), "asset root is a symlink".into());
        add_trusted_parent_watch(graph, root);
        return;
    }
    if !metadata.is_dir() {
        graph
            .discovery_errors
            .insert(root.to_path_buf(), "asset root is not a directory".into());
        add_trusted_parent_watch(graph, root);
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
            add_trusted_parent_watch(graph, directory);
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

#[cfg(test)]
fn observe_graph_with_no_follow(
    files: &BTreeSet<PathBuf>,
    no_follow: &BTreeSet<PathBuf>,
) -> Observation {
    let mut cache = BTreeMap::new();
    observe_graph_with_no_follow_cached(files, no_follow, &mut cache)
}

fn observe_graph_with_no_follow_cached(
    files: &BTreeSet<PathBuf>,
    no_follow: &BTreeSet<PathBuf>,
    cache: &mut BTreeMap<PathBuf, Result<[u8; 32], String>>,
) -> Observation {
    let nodes = files
        .iter()
        .map(|path| {
            let state = if no_follow.contains(path) {
                observe_node_without_following(path)
            } else {
                observe_node(path, cache)
            };
            (path.clone(), state)
        })
        .collect();
    Observation {
        nodes,
        discovery_errors: BTreeMap::new(),
    }
}

fn observe_node_without_following(path: &Path) -> NodeState {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return missing_node(),
        Err(error) => return unreadable_node(error.kind().to_string()),
    };
    let kind = if metadata.file_type().is_symlink() {
        NodeKind::Symlink
    } else if metadata.is_file() {
        NodeKind::RegularFile
    } else if metadata.is_dir() {
        NodeKind::Directory
    } else {
        NodeKind::Other
    };
    NodeState {
        kind,
        canonical: None,
        link_target: metadata
            .file_type()
            .is_symlink()
            .then(|| fs::read_link(path).ok())
            .flatten(),
        identity: Some(metadata_identity(&metadata)),
        content_sha256: None,
        readonly: Some(metadata.permissions().readonly()),
        error_kind: Some("OpaqueRejectedInput".into()),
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

fn directory_identity(path: &Path) -> Option<DirectoryIdentity> {
    let canonical = path.canonicalize().ok()?;
    let metadata = fs::metadata(&canonical).ok()?;
    metadata.is_dir().then(|| DirectoryIdentity {
        identity: metadata_identity(&metadata),
        canonical,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WatchChange {
    Remove(PathBuf),
    Add(PathBuf, DirectoryIdentity),
}

impl WatchChange {
    fn path(&self) -> &Path {
        match self {
            Self::Remove(path) | Self::Add(path, _) => path,
        }
    }

    fn action(&self) -> &'static str {
        match self {
            Self::Remove(_) => "retire",
            Self::Add(_, _) => "watch",
        }
    }

    fn to_path_op(&self) -> notify::PathOp {
        match self {
            Self::Remove(path) => notify::PathOp::unwatch(path),
            Self::Add(path, _) => notify::PathOp::watch_non_recursive(path),
        }
    }

    fn matches_path_op(&self, operation: &notify::PathOp) -> bool {
        match (self, operation) {
            (Self::Remove(expected), notify::PathOp::Unwatch(path)) => expected == path,
            (Self::Add(expected, _), notify::PathOp::Watch(path, config)) => {
                expected == path
                    && config.recursive_mode() == RecursiveMode::NonRecursive
                    && config.user_data().is_none()
            }
            _ => false,
        }
    }

    fn apply_to(&self, registered: &mut BTreeMap<PathBuf, DirectoryIdentity>) {
        match self {
            Self::Remove(path) => {
                registered.remove(path);
            }
            Self::Add(path, identity) => {
                registered.insert(path.clone(), identity.clone());
            }
        }
    }
}

fn planned_watch_changes(
    next: &BTreeMap<PathBuf, DirectoryIdentity>,
    prior: &BTreeMap<PathBuf, DirectoryIdentity>,
) -> Vec<WatchChange> {
    let mut changes = prior
        .iter()
        .filter(|(path, identity)| next.get(*path) != Some(*identity))
        .map(|(path, _)| WatchChange::Remove(path.clone()))
        .collect::<Vec<_>>();

    for (path, identity) in next {
        if prior.get(path) == Some(identity)
            || !fs::metadata(path).is_ok_and(|metadata| metadata.is_dir())
        {
            continue;
        }
        changes.push(WatchChange::Add(path.clone(), identity.clone()));
    }
    changes
}

fn apply_watches(
    watcher: &mut RecommendedWatcher,
    next: &BTreeMap<PathBuf, DirectoryIdentity>,
    prior: &BTreeMap<PathBuf, DirectoryIdentity>,
) -> Result<BTreeMap<PathBuf, DirectoryIdentity>, Error> {
    let changes = planned_watch_changes(next, prior);
    apply_watch_plan(watcher, &changes, prior)
}

fn apply_watch_plan(
    watcher: &mut RecommendedWatcher,
    changes: &[WatchChange],
    prior: &BTreeMap<PathBuf, DirectoryIdentity>,
) -> Result<BTreeMap<PathBuf, DirectoryIdentity>, Error> {
    let mut registered = prior.clone();
    let mut cursor = 0;
    let mut tolerated_error = None;

    while cursor < changes.len() {
        let end = changes.len();
        let submitted = changes[cursor..]
            .iter()
            .map(WatchChange::to_path_op)
            .collect::<Vec<_>>();
        let submitted_len = submitted.len();

        match watcher.update_paths(submitted) {
            Ok(()) => {
                for change in &changes[cursor..end] {
                    change.apply_to(&mut registered);
                }
                cursor = end;
            }
            Err(error) => {
                let Some(origin) = error.origin.as_ref() else {
                    return Err(native_watch_batch_error(error.source));
                };
                let Some(prefix_len) = submitted_len
                    .checked_sub(error.remaining.len())
                    .and_then(|count| count.checked_sub(1))
                else {
                    return Err(native_watch_contract_error(
                        "notify returned an impossible remaining-operation count",
                        &error,
                    ));
                };
                let Some(origin_index) = cursor.checked_add(prefix_len) else {
                    return Err(native_watch_contract_error(
                        "notify returned an overflowing operation prefix",
                        &error,
                    ));
                };
                let Some(change) = changes.get(origin_index) else {
                    return Err(native_watch_contract_error(
                        "notify returned an origin outside the submitted operation suffix",
                        &error,
                    ));
                };
                let Some(remaining_start) = origin_index.checked_add(1) else {
                    return Err(native_watch_contract_error(
                        "notify returned an overflowing operation origin",
                        &error,
                    ));
                };
                let Some(expected_remaining_len) = end.checked_sub(remaining_start) else {
                    return Err(native_watch_contract_error(
                        "notify returned an origin after the submitted operation suffix",
                        &error,
                    ));
                };
                let suffix_matches = error.remaining.len() == expected_remaining_len
                    && error
                        .remaining
                        .iter()
                        .zip(&changes[remaining_start..end])
                        .all(|(operation, planned)| planned.matches_path_op(operation));
                if !change.matches_path_op(origin) || !suffix_matches {
                    return Err(native_watch_contract_error(
                        "notify returned an origin or remaining suffix inconsistent with the watch plan",
                        &error,
                    ));
                }

                for applied in &changes[cursor..origin_index] {
                    applied.apply_to(&mut registered);
                }

                let tolerated = match change {
                    WatchChange::Remove(_) => {
                        matches!(&error.source.kind, notify::ErrorKind::WatchNotFound)
                    }
                    WatchChange::Add(_, _) => expected_missing_watch(&error.source),
                };
                if !tolerated {
                    return Err(native_watch_error(
                        change.action(),
                        change.path(),
                        error.source,
                    ));
                }

                match change {
                    WatchChange::Remove(path) => {
                        registered.remove(path);
                    }
                    WatchChange::Add(path, _) => {
                        registered.remove(path);
                    }
                }
                tolerated_error = Some(format!(
                    "{} {} failed with {:?} (paths: {:?})",
                    change.action(),
                    change.path().display(),
                    error.source.kind,
                    error.source.paths
                ));
                cursor = remaining_start;
            }
        }
    }

    if let Some(tolerated_error) = tolerated_error
        && !registered.is_empty()
    {
        reassert_registered_watch(watcher, &registered, &tolerated_error)?;
    }
    Ok(registered)
}

fn expected_missing_watch(error: &notify::Error) -> bool {
    match &error.kind {
        notify::ErrorKind::PathNotFound => true,
        notify::ErrorKind::Io(io_error) => matches!(
            io_error.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        ),
        _ => false,
    }
}

fn reassert_registered_watch(
    watcher: &mut RecommendedWatcher,
    registered: &BTreeMap<PathBuf, DirectoryIdentity>,
    tolerated_error: &str,
) -> Result<(), Error> {
    let candidate = registered.iter().find_map(|(path, expected)| {
        (directory_identity(path).as_ref() == Some(expected)).then_some(path)
    });
    let Some(path) = candidate else {
        return Err(Error::Invalid(format!(
            "cannot reassert preview watch after {tolerated_error}: no registered directory still matches its authorized identity"
        )));
    };
    watcher
        .watch(path, RecursiveMode::NonRecursive)
        .map_err(|error| {
            Error::Invalid(format!(
                "failed to reassert preview watch {} after {tolerated_error}: {error}",
                path.display()
            ))
        })
}

fn native_watch_batch_error(error: notify::Error) -> Error {
    Error::Invalid(format!(
        "failed to apply preview input watch batch: {:?} (paths: {:?})",
        error.kind, error.paths
    ))
}

fn native_watch_contract_error(message: &str, error: &notify::UpdatePathsError) -> Error {
    Error::Invalid(format!("{message}: {error:?}"))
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

fn event_should_enqueue(event: &notify::Event, output: &Path, cwd: &Path) -> bool {
    if event.need_rescan() {
        return true;
    }
    if !event_kind_is_relevant(&event.kind) {
        return false;
    }
    event.paths.is_empty()
        || event.paths.iter().any(|path| {
            let path = lexical_absolute(path, cwd);
            !path.starts_with(output)
                && !path
                    .components()
                    .any(|component| component.as_os_str() == ".git")
        })
}

fn lexical_absolute(path: &Path, cwd: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(name) => normalized.push(name),
        }
    }
    normalized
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
        FollowUpIntent, ProtectedInputPolicy, RequestKey, add_confined_declared_path, copy_tree,
        discover_input_declarations, event_kind_is_relevant, materialize_input_graph,
        measurement_changed, observe_graph, observe_graph_with_no_follow, output, public_url,
        refresh_inputs,
    };
    use crate::input::InputDeclarations;
    use crate::{BuildOptions, Error};
    use notify::Watcher;
    use sha2::Digest;
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::net::{IpAddr, SocketAddr};
    use std::path::{Path, PathBuf};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    use tempfile::TempDir;

    fn test_policy(
        output_root: &Path,
        assets: Option<&Path>,
    ) -> Result<ProtectedInputPolicy, Error> {
        let bound_output = output::resolve_prospective(output_root)?;
        ProtectedInputPolicy::from_output_root(bound_output, assets)
    }

    fn test_copy_assets(source: &Path, served: &Path, output_root: &Path) -> Result<(), Error> {
        let policy = test_policy(output_root, Some(source))?;
        let bound_source = policy
            .assets_root()
            .ok_or_else(|| Error::Invalid("test assets authority is unavailable".into()))?;
        super::copy_assets(source, bound_source, served, policy.output_root(), &policy)
    }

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

    #[cfg(unix)]
    #[test]
    fn prospective_output_keeps_os_parent_semantics_after_symlink() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().expect("output spelling fixture");
        let project = temp.path().join("project");
        fs::create_dir_all(project.join("physical/subdir")).expect("create physical parent");
        symlink(project.join("physical/subdir"), project.join("alias"))
            .expect("alias nested directory");
        let requested = project.join("alias/../preview");
        let policy =
            test_policy(&requested, None).expect("resolve with OS symlink and parent semantics");
        assert_eq!(
            policy.output_root(),
            project
                .join("physical")
                .canonicalize()
                .unwrap()
                .join("preview")
        );
    }

    #[cfg(unix)]
    #[test]
    fn retargeted_assets_are_opaque_without_revoking_independent_config_role() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().expect("asset authority fixture");
        let project = temp.path().join("project");
        let first = temp.path().join("A/subdir");
        let second = temp.path().join("B/subdir");
        fs::create_dir_all(&first).expect("create original asset directory");
        fs::create_dir_all(&second).expect("create replacement directory");
        let independent_config = second.join("config.json");
        let asset_only = second.join("asset-only.csv");
        fs::write(&independent_config, b"{}\n").expect("write independent config");
        fs::write(&asset_only, b"private asset referent").expect("write target-only asset");
        let alias = project.join("alias");
        fs::create_dir_all(&project).expect("create project");
        symlink(temp.path().join("A"), &alias).expect("point alias at original assets");
        let lexical_assets = alias.join("subdir");
        let policy = test_policy(&project.join("preview"), Some(&lexical_assets))
            .expect("capture original physical assets root");
        fs::remove_file(&alias).expect("remove old alias");
        symlink(temp.path().join("B"), &alias).expect("retarget alias");

        let declarations = InputDeclarations {
            allowed: BTreeSet::from([independent_config.clone()]),
            asset_roots: BTreeSet::from([lexical_assets.clone()]),
            ..InputDeclarations::default()
        };
        let graph = materialize_input_graph(&policy, declarations.clone(), declarations)
            .expect("materialize independently allowed config and rejected assets");
        assert!(graph.files.contains(&independent_config));
        assert!(!graph.files.contains(&asset_only));
        assert!(graph.no_follow.contains(&alias), "{:?}", graph.no_follow);
        assert!(graph.discovery_errors.contains_key(&lexical_assets));
        assert_eq!(fs::read(&asset_only).unwrap(), b"private asset referent");
    }

    #[test]
    fn public_url_formats_ipv4_ipv6_prefix_and_generated_entry() {
        let ipv4 = public_url(
            SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 4321),
            "/docs",
            "/guide/start/",
        );
        assert_eq!(ipv4, "http://127.0.0.1:4321/docs/guide/start/");

        let ipv6 = public_url(
            SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), 4321),
            "/docs",
            "/guide/start/",
        );
        assert_eq!(ipv6, "http://[::1]:4321/docs/guide/start/");
    }

    #[test]
    fn pending_follow_up_survives_equal_measurements_until_an_attempt_begins() {
        let temp = TempDir::new().expect("follow-up observation fixture");
        let page = temp.path().join("page.md");
        fs::write(&page, b"initial source").expect("write initial input");
        let files = BTreeSet::from([page.clone()]);
        let initial = observe_graph(&files);

        let mut intent = FollowUpIntent::new(false);
        fs::write(&page, b"changed source").expect("write build-time source change");
        let changed = observe_graph(&files);
        intent.note_build_change(initial != changed);
        assert!(intent.required(false));

        let current = observe_graph(&files);
        assert_eq!(changed, current, "deadline scan sees the new baseline");
        assert!(
            intent.required(changed != current),
            "equal debounce scans preserve intent"
        );
        intent.begin_attempt();
        assert!(
            !intent.required(changed != current),
            "a real attempt consumes the intent"
        );
        fs::write(&page, b"second build-time edit").expect("write later source change");
        let during_attempt = observe_graph(&files);
        intent.note_build_change(current != during_attempt);
        assert!(
            intent.required(current != during_attempt),
            "a later build-time edit queues another attempt"
        );
    }

    #[test]
    fn production_success_adoption_projects_only_retired_good_keys() {
        let temp = TempDir::new().expect("success adoption fixture");
        let project = temp.path().join("project");
        fs::create_dir(&project).expect("create project root");
        let old_good = project.join("old-good.md");
        let page = project.join("latest.md");
        fs::write(&old_good, b"old good").expect("write old-good input");
        fs::write(&page, b"A").expect("write successful attempt input A");
        let output_root = temp.path().join("preview");
        let policy = test_policy(&output_root, None).expect("bind output boundary");
        let old_good_scope = InputDeclarations {
            allowed: BTreeSet::from([old_good.clone()]),
            ..InputDeclarations::default()
        };
        let attempt_latest = InputDeclarations {
            allowed: BTreeSet::from([page.clone()]),
            ..InputDeclarations::default()
        };
        let attempt_scope = old_good_scope.union(&attempt_latest);
        let mut previous =
            materialize_input_graph(&policy, attempt_scope.clone(), attempt_latest.clone())
                .unwrap();
        let mut intent = FollowUpIntent::new(false);
        intent.begin_attempt();

        let first_post =
            materialize_input_graph(&policy, attempt_scope, attempt_latest.clone()).unwrap();
        intent.adopt_measurement(&mut previous, first_post, &BTreeSet::new());
        assert!(!intent.required(false), "unchanged A observation settles");

        let retired = super::declaration_request_keys(&old_good_scope);
        let stable =
            materialize_input_graph(&policy, attempt_latest.clone(), attempt_latest.clone())
                .unwrap();
        intent.adopt_measurement(&mut previous, stable.clone(), &retired);
        assert!(!intent.required(false), "retirement-only success settles");
        assert!(
            !previous
                .measurements
                .contains_key(&RequestKey::Allowed(old_good))
        );

        fs::write(&page, b"B").expect("edit retained input after success");
        let later =
            materialize_input_graph(&policy, attempt_latest.clone(), attempt_latest).unwrap();
        intent.adopt_measurement(&mut previous, later, &BTreeSet::new());
        assert!(
            intent.required(false),
            "retained A→A→B edit remains pending"
        );
    }

    #[test]
    fn production_failure_adoption_replaces_latest_without_retiring_it() {
        let temp = TempDir::new().expect("failure adoption fixture");
        let project = temp.path().join("project");
        fs::create_dir(&project).expect("create project root");
        let old_good = project.join("old-good.md");
        let failed_b = project.join("failed-b.md");
        let current_c = project.join("current-c.md");
        fs::write(&old_good, b"good").expect("write old-good input");
        fs::write(&failed_b, b"B").expect("write failed attempt input B");
        let output_root = temp.path().join("preview");
        let policy = test_policy(&output_root, None).expect("bind output boundary");
        let old_good_scope = InputDeclarations {
            allowed: BTreeSet::from([old_good.clone()]),
            ..InputDeclarations::default()
        };
        let latest_b = InputDeclarations {
            allowed: BTreeSet::from([failed_b.clone()]),
            ..InputDeclarations::default()
        };
        let scope_b = old_good_scope.union(&latest_b);
        let mut previous = materialize_input_graph(&policy, scope_b.clone(), latest_b).unwrap();
        let mut intent = FollowUpIntent::new(false);
        intent.begin_attempt();
        let first_post = materialize_input_graph(
            &policy,
            scope_b,
            InputDeclarations {
                allowed: BTreeSet::from([failed_b.clone()]),
                ..InputDeclarations::default()
            },
        )
        .unwrap();
        intent.adopt_measurement(&mut previous, first_post, &BTreeSet::new());
        assert!(
            !intent.required(false),
            "unchanged failed B observation settles"
        );

        let latest_c = InputDeclarations {
            allowed: BTreeSet::from([current_c.clone()]),
            ..InputDeclarations::default()
        };
        let scope_c = old_good_scope.union(&latest_c);
        let after_failure =
            materialize_input_graph(&policy, scope_c.clone(), latest_c.clone()).unwrap();
        intent.adopt_measurement(&mut previous, after_failure, &BTreeSet::new());
        assert!(
            intent.required(false),
            "failure replacement preserves intent"
        );
        assert!(
            !previous
                .measurements
                .contains_key(&RequestKey::Allowed(failed_b))
        );
        assert!(
            previous
                .measurements
                .contains_key(&RequestKey::Allowed(current_c.clone()))
        );

        fs::write(&current_c, b"C repaired").expect("create current recovery input C");
        let repaired = materialize_input_graph(&policy, scope_c, latest_c).unwrap();
        intent.adopt_measurement(&mut previous, repaired, &BTreeSet::new());
        assert!(intent.required(false), "current C repair remains pending");
    }

    #[test]
    fn current_error_clearing_and_asset_membership_are_request_owned() {
        let temp = TempDir::new().expect("request-owned measurement fixture");
        let project = temp.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let config = project.join("config.json");
        fs::write(&config, b"{}").unwrap();
        let assets = temp.path().join("assets");
        fs::create_dir(&assets).unwrap();
        let member = assets.join("download.csv");
        fs::write(&member, b"id,value\n1,old\n").unwrap();
        let output_root = temp.path().join("preview");
        let policy = test_policy(&output_root, Some(&assets)).unwrap();
        let key = RequestKey::Allowed(config.clone());
        let bad_current = InputDeclarations {
            allowed: BTreeSet::from([config.clone()]),
            asset_roots: BTreeSet::from([assets.clone()]),
            errors: BTreeMap::from([(config.clone(), "current parse error".into())]),
            ..InputDeclarations::default()
        };
        let bad =
            materialize_input_graph(&policy, bad_current.clone(), bad_current.clone()).unwrap();
        assert_eq!(
            bad.measurements[&key]
                .errors
                .get(&config)
                .map(String::as_str),
            Some("current parse error")
        );
        assert!(
            bad.measurements[&RequestKey::Assets(assets.clone())]
                .nodes
                .contains_key(&member)
        );

        let cleared = InputDeclarations {
            allowed: BTreeSet::from([config.clone()]),
            asset_roots: BTreeSet::from([assets.clone()]),
            ..InputDeclarations::default()
        };
        let after_clear =
            materialize_input_graph(&policy, cleared.clone(), cleared.clone()).unwrap();
        assert!(after_clear.measurements[&key].errors.is_empty());
        assert!(super::measurement_changed(&bad, &after_clear));

        fs::remove_file(&member).unwrap();
        let after_delete =
            materialize_input_graph(&policy, cleared.clone(), cleared.clone()).unwrap();
        assert!(super::measurement_changed(&after_clear, &after_delete));
        assert!(
            !after_delete.measurements[&RequestKey::Assets(assets)]
                .nodes
                .contains_key(&member)
        );
    }

    #[test]
    fn superseded_failed_request_scope_retires_without_a_success() {
        let temp = TempDir::new().expect("declaration retention fixture");
        let project = temp.path().join("project");
        copy_tree(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
            &project,
        )
        .expect("copy real author fixture");
        let config_path = project.join("config.json");
        let build = BuildOptions::new(&config_path, temp.path().join("preview"));
        let policy = test_policy(&build.output, None).unwrap();
        let generation = crate::GenerationOptions::default();
        let last_good = discover_input_declarations(&build, None, &generation, &policy).unwrap();
        let original_config = fs::read(&config_path).unwrap();
        let select_page = |path: &str| {
            let mut config: serde_json::Value = serde_json::from_slice(&original_config).unwrap();
            config["pages"][0]["source"] = serde_json::Value::String(path.into());
            fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
        };

        let path_a = project.join("content/a/page.md");
        let path_b = project.join("content/b/page.md");
        let path_c = project.join("content/c/page.md");
        fs::create_dir_all(path_a.parent().unwrap()).unwrap();
        fs::create_dir_all(path_b.parent().unwrap()).unwrap();
        fs::create_dir_all(path_c.parent().unwrap()).unwrap();

        let mut native = notify::RecommendedWatcher::new(
            |_: notify::Result<notify::Event>| {},
            notify::Config::default(),
        )
        .expect("create actual RecommendedWatcher");
        let mut registered = BTreeMap::new();

        select_page("content/a/page.md");
        let latest_a = discover_input_declarations(&build, None, &generation, &policy).unwrap();
        let failed_a =
            materialize_input_graph(&policy, last_good.union(&latest_a), latest_a.clone()).unwrap();
        assert!(failed_a.files.contains(&path_a));
        assert!(
            failed_a
                .watch_dirs
                .contains_key(&path_a.parent().unwrap().canonicalize().unwrap())
        );
        registered = super::apply_watches(&mut native, &failed_a.watch_dirs, &registered)
            .expect("register actual A and shared dependency watches");
        let directory_a = path_a.parent().unwrap().canonicalize().unwrap();
        let directory_b = path_b.parent().unwrap().canonicalize().unwrap();
        let directory_c = path_c.parent().unwrap().canonicalize().unwrap();
        assert!(registered.contains_key(&directory_a));

        select_page("content/b/page.md");
        let failed_b = refresh_inputs(&build, None, &generation, &last_good, &policy).unwrap();
        assert!(!failed_b.files.contains(&path_a));
        assert!(failed_b.files.contains(&path_b));
        assert!(
            !failed_b
                .watch_dirs
                .contains_key(&path_a.parent().unwrap().canonicalize().unwrap())
        );
        assert!(
            failed_b
                .watch_dirs
                .contains_key(&path_b.parent().unwrap().canonicalize().unwrap())
        );
        registered = super::apply_watches(&mut native, &failed_b.watch_dirs, &registered)
            .expect("retire actual A and register B");
        assert!(!registered.contains_key(&directory_a));
        assert!(registered.contains_key(&directory_b));

        select_page("content/c/page.md");
        let failed_c = refresh_inputs(&build, None, &generation, &last_good, &policy).unwrap();
        assert!(!failed_c.files.contains(&path_a));
        assert!(!failed_c.files.contains(&path_b));
        assert!(failed_c.files.contains(&path_c));
        assert!(
            !failed_c
                .watch_dirs
                .contains_key(&path_a.parent().unwrap().canonicalize().unwrap())
        );
        assert!(
            !failed_c
                .watch_dirs
                .contains_key(&path_b.parent().unwrap().canonicalize().unwrap())
        );
        assert!(
            failed_c
                .watch_dirs
                .contains_key(&path_c.parent().unwrap().canonicalize().unwrap())
        );
        registered = super::apply_watches(&mut native, &failed_c.watch_dirs, &registered)
            .expect("retire actual B and register C");
        assert!(!registered.contains_key(&directory_a));
        assert!(!registered.contains_key(&directory_b));
        assert!(registered.contains_key(&directory_c));
        assert!(super::measurement_changed(&failed_b, &failed_c));

        fs::write(&path_c, "# Current recovery input\n").unwrap();
        let recovered = refresh_inputs(&build, None, &generation, &last_good, &policy).unwrap();
        assert!(super::measurement_changed(&failed_c, &recovered));
        assert_eq!(
            recovered.observation.nodes[&path_c].content_sha256,
            Some(sha2::Sha256::digest(b"# Current recovery input\n").into())
        );
    }

    fn assert_real_file_event(
        receiver: &mpsc::Receiver<notify::Result<notify::Event>>,
        file: &Path,
    ) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let event = receiver
                .recv_timeout(remaining)
                .expect("actual watcher reports the new child file");
            let event = event.expect("actual watcher event is valid");
            if event.paths.iter().any(|path| path == file) {
                return;
            }
        }
    }

    struct NativeWatchFixture {
        _watcher: notify::RecommendedWatcher,
        _temp: TempDir,
        event_rx: mpsc::Receiver<notify::Result<notify::Event>>,
        observed_file: PathBuf,
    }

    fn assert_actual_watch_set(
        watcher: &notify::RecommendedWatcher,
        retained: &Path,
        retired: Option<&Path>,
    ) {
        let paths = watcher
            .watched_paths()
            .expect("actual watcher reports its watched paths");
        assert!(paths.iter().any(|path| {
            path.path == retained && path.recursive_mode == notify::RecursiveMode::NonRecursive
        }));
        if let Some(retired) = retired {
            assert!(!paths.iter().any(|path| path.path == retired));
        }
    }

    fn stale_native_removal_fixture() -> NativeWatchFixture {
        let temp = TempDir::new().expect("watch transition fixture");
        let directory_a = temp.path().join("a");
        let directory_b = temp.path().join("b");
        fs::create_dir_all(&directory_a).expect("create A");
        fs::create_dir_all(&directory_b).expect("create B");
        let identity_a = super::directory_identity(&directory_a).expect("identity for A");
        let identity_b = super::directory_identity(&directory_b).expect("identity for B");
        let prior = BTreeMap::from([(identity_a.canonical.clone(), identity_a.clone())]);
        let next = BTreeMap::from([(identity_b.canonical.clone(), identity_b.clone())]);
        let changes = super::planned_watch_changes(&next, &prior);
        assert_eq!(
            changes,
            vec![
                super::WatchChange::Remove(identity_a.canonical.clone()),
                super::WatchChange::Add(identity_b.canonical.clone(), identity_b.clone()),
            ]
        );

        let (event_tx, event_rx) = mpsc::channel();
        let mut watcher = notify::RecommendedWatcher::new(
            move |event| {
                let _ = event_tx.send(event);
            },
            notify::Config::default(),
        )
        .expect("create actual RecommendedWatcher");
        watcher
            .watch(&identity_a.canonical, notify::RecursiveMode::NonRecursive)
            .expect("watch actual A");
        watcher
            .unwatch(&identity_a.canonical)
            .expect("remove A from actual native watcher while logical map stays stale");
        assert!(
            !watcher
                .watched_paths()
                .expect("actual watcher reports its watched paths")
                .iter()
                .any(|path| path.path == identity_a.canonical)
        );

        let registered = super::apply_watch_plan(&mut watcher, &changes, &prior)
            .expect("continue after stale A");
        assert!(!registered.contains_key(&identity_a.canonical));
        assert_eq!(registered.get(&identity_b.canonical), Some(&identity_b));
        assert_actual_watch_set(&watcher, &identity_b.canonical, Some(&identity_a.canonical));

        NativeWatchFixture {
            _watcher: watcher,
            _temp: temp,
            event_rx,
            observed_file: identity_b.canonical.join("new-child.txt"),
        }
    }

    #[test]
    fn stale_native_removal_consumes_its_origin_before_a_real_add() {
        let _fixture = stale_native_removal_fixture();
    }

    #[test]
    #[ignore = "host-dependent raw native callback timing diagnostic; service recovery is tested separately"]
    fn native_callback_diagnostic_stale_removal_delivers_child_event() {
        let fixture = stale_native_removal_fixture();
        fs::write(&fixture.observed_file, b"actual watcher event").expect("write under retained B");
        assert_real_file_event(&fixture.event_rx, &fixture.observed_file);
    }

    fn missing_planned_add_fixture() -> NativeWatchFixture {
        let temp = TempDir::new().expect("watch transition fixture");
        let directory_a = temp.path().join("a");
        let directory_b = temp.path().join("b");
        fs::create_dir_all(&directory_a).expect("create A");
        fs::create_dir_all(&directory_b).expect("create B");
        let identity_a = super::directory_identity(&directory_a).expect("identity for A");
        let identity_b = super::directory_identity(&directory_b).expect("identity for B");
        let prior = BTreeMap::new();
        let next = BTreeMap::from([
            (identity_a.canonical.clone(), identity_a.clone()),
            (identity_b.canonical.clone(), identity_b.clone()),
        ]);
        let changes = super::planned_watch_changes(&next, &prior);
        assert_eq!(
            changes,
            vec![
                super::WatchChange::Add(identity_a.canonical.clone(), identity_a.clone()),
                super::WatchChange::Add(identity_b.canonical.clone(), identity_b.clone()),
            ]
        );

        let (event_tx, event_rx) = mpsc::channel();
        let mut watcher = notify::RecommendedWatcher::new(
            move |event| {
                let _ = event_tx.send(event);
            },
            notify::Config::default(),
        )
        .expect("create actual RecommendedWatcher");
        fs::remove_dir_all(&identity_a.canonical).expect("remove planned A before applying");

        let registered = super::apply_watch_plan(&mut watcher, &changes, &prior)
            .expect("skip missing A and apply B");
        assert!(!registered.contains_key(&identity_a.canonical));
        assert_eq!(registered.get(&identity_b.canonical), Some(&identity_b));
        assert_actual_watch_set(&watcher, &identity_b.canonical, Some(&identity_a.canonical));

        NativeWatchFixture {
            _watcher: watcher,
            _temp: temp,
            event_rx,
            observed_file: identity_b.canonical.join("new-child.txt"),
        }
    }

    #[test]
    fn missing_planned_add_consumes_its_origin_before_the_next_real_add() {
        let _fixture = missing_planned_add_fixture();
    }

    #[test]
    #[ignore = "host-dependent raw native callback timing diagnostic; service recovery is tested separately"]
    fn native_callback_diagnostic_missing_add_delivers_child_event() {
        let fixture = missing_planned_add_fixture();
        fs::write(&fixture.observed_file, b"actual watcher event").expect("write under retained B");
        assert_real_file_event(&fixture.event_rx, &fixture.observed_file);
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
        test_copy_assets(&source, &served, &output).expect("merge distinct files");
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
        let error = test_copy_assets(&source, &served, &output).expect_err("file collision fails");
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
        let error = test_copy_assets(&source, &served, &output).expect_err("case collision fails");
        assert!(error.to_string().contains("collides"));
        assert_eq!(
            fs::read(served.join("assets/logo.svg")).expect("read generated file"),
            b"generated"
        );
    }

    #[test]
    fn copy_assets_rejects_generated_assets_root_spelling_before_copy() {
        let temp = TempDir::new().expect("asset root spelling fixture");
        let source = temp.path().join("author-assets");
        let served = temp.path().join("served");
        let output = temp.path().join("preview-output");
        fs::create_dir_all(&source).expect("create source tree");
        fs::create_dir_all(served.join("Assets")).expect("create differently spelled output root");
        fs::create_dir_all(&output).expect("create output root");
        fs::write(source.join("new.csv"), b"staged").expect("write source file");
        fs::write(served.join("Assets/kept.css"), b"generated").expect("write sentinel");

        let error = test_copy_assets(&source, &served, &output)
            .expect_err("root spelling collision is rejected");
        assert!(error.to_string().contains("spelling collides"));
        assert!(!served.join("Assets/new.csv").exists());
        assert_eq!(
            fs::read(served.join("Assets/kept.css")).expect("read generated sentinel"),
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
    fn request_owned_adoption_detects_same_byte_symlink_identity_after_good_retirement() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().expect("same-byte alias adoption fixture");
        let root = temp.path().join("project");
        fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let first = root.join("first.md");
        let second = root.join("second.md");
        let alias = root.join("current.md");
        let old_good = root.join("old-good.md");
        fs::write(&first, b"same bytes\n").unwrap();
        fs::write(&second, b"same bytes\n").unwrap();
        fs::write(&old_good, b"last good\n").unwrap();
        symlink(&first, &alias).unwrap();
        let policy = test_policy(&temp.path().join("preview"), None).unwrap();
        let old_scope = InputDeclarations {
            allowed: BTreeSet::from([old_good.clone()]),
            ..InputDeclarations::default()
        };
        let latest = InputDeclarations {
            allowed: BTreeSet::from([alias.clone()]),
            ..InputDeclarations::default()
        };
        let scope = old_scope.union(&latest);
        let mut prior = materialize_input_graph(&policy, scope.clone(), latest.clone()).unwrap();
        let before = prior.measurements[&RequestKey::Allowed(alias.clone())].nodes[&alias].clone();
        let mut intent = FollowUpIntent::new(false);
        intent.begin_attempt();
        let first_post = materialize_input_graph(&policy, scope, latest.clone()).unwrap();
        intent.adopt_measurement(&mut prior, first_post, &BTreeSet::new());
        assert!(
            !intent.required(false),
            "equal first post-build observation settles"
        );
        let successful = materialize_input_graph(&policy, latest.clone(), latest.clone()).unwrap();
        intent.adopt_measurement(
            &mut prior,
            successful,
            &super::declaration_request_keys(&old_scope),
        );
        assert!(
            !prior
                .measurements
                .contains_key(&RequestKey::Allowed(old_good))
        );
        assert!(
            !intent.required(false),
            "successful scope retirement settles"
        );

        fs::remove_file(&alias).unwrap();
        symlink(&second, &alias).unwrap();
        let retargeted = materialize_input_graph(&policy, latest.clone(), latest).unwrap();
        let after =
            retargeted.measurements[&RequestKey::Allowed(alias.clone())].nodes[&alias].clone();
        assert_eq!(before.content_sha256, after.content_sha256);
        assert_ne!(before.canonical, after.canonical);
        assert_ne!(before.link_target, after.link_target);
        assert_ne!(before.identity, after.identity);
        intent.adopt_measurement(&mut prior, retargeted, &BTreeSet::new());
        assert!(
            intent.required(false),
            "same bytes with a new referent remain pending"
        );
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

    #[cfg(unix)]
    #[test]
    fn confined_directory_root_alias_reads_and_tracks_retargeted_outside_contents() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().expect("confined root alias fixture");
        let first = temp.path().join("outside-a");
        let second = temp.path().join("outside-b");
        fs::create_dir(&first).expect("create first authorized root");
        fs::create_dir(&second).expect("create second authorized root");
        fs::write(first.join("style.css"), b"body { color: navy; }\n")
            .expect("write first stylesheet");
        fs::write(second.join("style.css"), b"body { color: teal; }\n")
            .expect("write replacement stylesheet");
        let alias = temp.path().join("theme-root");
        symlink(&first, &alias).expect("create authorized directory alias");
        let policy =
            test_policy(&temp.path().join("preview"), None).expect("bind preview output boundary");
        let request = crate::input::ConfinedInput {
            root: alias.clone(),
            relative: PathBuf::from("style.css"),
        };
        let declarations = InputDeclarations {
            confined: BTreeSet::from([request.clone()]),
            ..InputDeclarations::default()
        };

        let initial = materialize_input_graph(&policy, declarations.clone(), declarations.clone())
            .expect("materialize authorized aliased root");
        let key = RequestKey::Confined(request.clone());
        let first_physical = first.canonicalize().unwrap();
        assert!(initial.files.contains(&alias));
        assert!(initial.files.contains(&first_physical));
        assert_eq!(
            initial.measurements[&key].nodes[&alias]
                .canonical
                .as_deref(),
            Some(first_physical.as_path())
        );
        assert!(
            initial.watch_dirs.contains_key(&first_physical),
            "watch the directory actually used by the confined reader"
        );
        assert_eq!(
            crate::read_icon_input_with_policy(
                &alias,
                Path::new("style.css"),
                "theme stylesheet",
                Some(&policy),
            )
            .expect("read confined input through authorized root alias"),
            b"body { color: navy; }\n"
        );

        fs::write(first.join("style.css"), b"body { color: olive; }\n")
            .expect("edit content through unchanged alias");
        let edited = materialize_input_graph(&policy, declarations.clone(), declarations.clone())
            .expect("remeasure changed aliased input");
        assert!(measurement_changed(&initial, &edited));
        assert_eq!(
            crate::read_icon_input_with_policy(
                &alias,
                Path::new("style.css"),
                "theme stylesheet",
                Some(&policy),
            )
            .expect("read edited content through alias"),
            b"body { color: olive; }\n"
        );

        fs::remove_file(&alias).expect("remove original alias");
        symlink(&second, &alias).expect("retarget alias to another authorized root");
        let retargeted = materialize_input_graph(&policy, declarations.clone(), declarations)
            .expect("remeasure retargeted alias");
        assert!(measurement_changed(&edited, &retargeted));
        assert!(
            retargeted
                .watch_dirs
                .contains_key(&second.canonicalize().unwrap())
        );
        assert!(
            !retargeted
                .watch_dirs
                .contains_key(&first.canonicalize().unwrap())
        );
        assert_eq!(
            crate::read_icon_input_with_policy(
                &alias,
                Path::new("style.css"),
                "theme stylesheet",
                Some(&policy),
            )
            .expect("read through safely retargeted root alias"),
            b"body { color: teal; }\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn confined_directory_root_alias_into_output_is_opaque_before_reading() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().expect("confined output alias fixture");
        let output = temp.path().join("preview");
        let generated = output.join("site");
        fs::create_dir_all(&generated).expect("create managed generated site");
        fs::write(generated.join("style.css"), b"generated content")
            .expect("write generated stylesheet");
        let alias = temp.path().join("theme-root");
        symlink(&generated, &alias).expect("create alias into managed output");
        let policy = test_policy(&output, None).expect("bind managed output");
        let request = crate::input::ConfinedInput {
            root: alias.clone(),
            relative: PathBuf::from("style.css"),
        };
        let declarations = InputDeclarations {
            confined: BTreeSet::from([request.clone()]),
            ..InputDeclarations::default()
        };
        let graph = materialize_input_graph(&policy, declarations.clone(), declarations)
            .expect("record rejected current output alias opaquely");

        let bound_output = policy.output_root().to_path_buf();
        assert!(graph.files.contains(&alias));
        assert!(graph.no_follow.contains(&alias));
        assert_eq!(graph.files, BTreeSet::from([alias.clone()]));
        assert!(
            !graph
                .files
                .iter()
                .any(|path| path.starts_with(&bound_output))
        );
        assert!(
            !graph
                .watch_dirs
                .keys()
                .any(|path| path.starts_with(&bound_output))
        );
        assert!(
            graph
                .watch_dirs
                .contains_key(&temp.path().canonicalize().unwrap())
        );
        let key = RequestKey::Confined(request);
        let measurement = &graph.measurements[&key];
        assert!(
            measurement
                .errors
                .values()
                .any(|error| { error.contains("managed preview output") })
        );
        let alias_node = &measurement.nodes[&alias];
        assert_eq!(alias_node.kind, super::NodeKind::Symlink);
        assert_eq!(alias_node.canonical, None);
        assert_eq!(alias_node.content_sha256, None);
        assert_eq!(
            measurement.nodes.keys().cloned().collect::<BTreeSet<_>>(),
            BTreeSet::from([alias.clone()])
        );
        assert!(measurement.nodes.values().all(|node| {
            node.canonical
                .as_ref()
                .is_none_or(|path| !path.starts_with(&bound_output))
                && node.content_sha256.is_none()
        }));
        assert!(
            crate::read_icon_input_with_policy(
                &alias,
                Path::new("style.css"),
                "theme stylesheet",
                Some(&policy),
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn confined_terminal_child_link_is_opaque_then_repairs_to_real_file() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().expect("confined terminal-link repair fixture");
        let root = temp.path().join("project");
        let outside = temp.path().join("outside");
        fs::create_dir(&root).expect("create trusted root");
        fs::create_dir(&outside).expect("create outside referent parent");
        let child = root.join("style.css");
        let referent = outside.join("style.css");
        let referent_bytes = b"outside target must stay opaque\n";
        fs::write(&referent, referent_bytes).expect("write regular link referent");
        symlink(&referent, &child).expect("create forbidden terminal child link");
        let policy =
            test_policy(&temp.path().join("preview"), None).expect("bind preview output boundary");
        let request = crate::input::ConfinedInput {
            root: root.clone(),
            relative: PathBuf::from("style.css"),
        };
        let declarations = InputDeclarations {
            confined: BTreeSet::from([request.clone()]),
            ..InputDeclarations::default()
        };
        let key = RequestKey::Confined(request);

        let blocked = materialize_input_graph(&policy, declarations.clone(), declarations.clone())
            .expect("materialize forbidden terminal child link");
        let blocked_measurement = &blocked.measurements[&key];
        let blocked_child = &blocked_measurement.nodes[&child];
        assert_eq!(blocked_child.kind, super::NodeKind::Symlink);
        assert_eq!(blocked_child.canonical, None);
        assert_eq!(blocked_child.content_sha256, None);
        assert!(blocked_measurement.errors.contains_key(&child));
        assert!(blocked.files.contains(&child));
        assert!(blocked.no_follow.contains(&child));
        assert!(!blocked.files.contains(&referent));
        let outside_physical = outside.canonicalize().unwrap();
        assert!(
            !blocked
                .watch_dirs
                .keys()
                .any(|path| path.starts_with(&outside_physical))
        );
        assert!(
            crate::read_icon_input_with_policy(
                &root,
                Path::new("style.css"),
                "theme stylesheet",
                Some(&policy),
            )
            .is_err()
        );

        let real_bytes = b"repaired real child stylesheet\n";
        fs::remove_file(&child).expect("remove forbidden child link");
        fs::write(&child, real_bytes).expect("replace link with a real regular child");
        let repaired = materialize_input_graph(&policy, declarations.clone(), declarations)
            .expect("materialize repaired terminal child");
        assert!(measurement_changed(&blocked, &repaired));
        let repaired_measurement = &repaired.measurements[&key];
        let repaired_child = &repaired_measurement.nodes[&child];
        assert_eq!(repaired_child.kind, super::NodeKind::RegularFile);
        let expected_hash: [u8; 32] = sha2::Sha256::digest(real_bytes).into();
        assert_eq!(repaired_child.content_sha256, Some(expected_hash));
        assert!(!repaired_measurement.errors.contains_key(&child));
        assert!(!repaired.files.contains(&referent));
        assert!(
            !repaired
                .watch_dirs
                .keys()
                .any(|path| path.starts_with(&outside_physical))
        );
        assert_eq!(
            crate::read_icon_input_with_policy(
                &root,
                Path::new("style.css"),
                "theme stylesheet",
                Some(&policy),
            )
            .expect("read repaired regular child"),
            real_bytes
        );
    }

    #[cfg(unix)]
    #[test]
    fn confined_intermediate_file_is_opaque_and_typed_measurements_beat_flat_map() {
        use std::fs::File;
        use std::os::unix::fs::MetadataExt;

        let temp = TempDir::new().expect("confined structural blocker fixture");
        let root = temp.path().join("project");
        fs::create_dir(&root).expect("create project");
        let root = root.canonicalize().unwrap();
        let blocker = root.join("blocker");
        fs::write(&blocker, b"aaaa").expect("write actual regular-file blocker");
        let output_root = temp.path().join("preview");
        let policy = test_policy(&output_root, None).expect("bind output authority");
        let allowed = InputDeclarations {
            allowed: BTreeSet::from([blocker.clone()]),
            ..InputDeclarations::default()
        };
        let confined_key = RequestKey::Confined(crate::input::ConfinedInput {
            root: root.clone(),
            relative: PathBuf::from("blocker/style.css"),
        });
        let confined = InputDeclarations {
            confined: BTreeSet::from([crate::input::ConfinedInput {
                root: root.clone(),
                relative: PathBuf::from("blocker/style.css"),
            }]),
            ..InputDeclarations::default()
        };
        let combined = allowed.union(&confined);
        let before = materialize_input_graph(&policy, combined.clone(), combined.clone())
            .expect("materialize actual mixed-role blocker");
        let blocked_measurement = &before.measurements[&confined_key];
        let blocked_node = &blocked_measurement.nodes[&blocker];
        assert_eq!(blocked_node.kind, super::NodeKind::RegularFile);
        assert_eq!(blocked_node.canonical, None);
        assert_eq!(blocked_node.content_sha256, None);
        assert!(blocked_measurement.errors.contains_key(&blocker));
        assert!(!before.files.contains(&blocker.join("style.css")));
        assert!(
            before
                .watch_dirs
                .contains_key(&root.canonicalize().unwrap())
        );

        let original_time = fs::metadata(&blocker).unwrap().modified().unwrap();
        let original_identity = fs::metadata(&blocker).unwrap().ino();
        fs::write(&blocker, b"bbbb").expect("edit blocker bytes in place");
        File::options()
            .write(true)
            .open(&blocker)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(original_time))
            .expect("restore mtime after equal-length edit");
        assert_eq!(fs::metadata(&blocker).unwrap().ino(), original_identity);

        let after = materialize_input_graph(&policy, combined.clone(), combined.clone())
            .expect("remeasure actual mixed-role blocker");
        assert_eq!(
            before.observation, after.observation,
            "flat last-writer view is unchanged"
        );
        assert!(measurement_changed(&before, &after));
        assert_ne!(
            before.measurements[&RequestKey::Allowed(blocker.clone())].nodes[&blocker]
                .content_sha256,
            after.measurements[&RequestKey::Allowed(blocker.clone())].nodes[&blocker]
                .content_sha256
        );
        let after_blocked = &after.measurements[&confined_key].nodes[&blocker];
        assert_eq!(after_blocked.canonical, None);
        assert_eq!(after_blocked.content_sha256, None);
    }

    #[cfg(unix)]
    #[test]
    fn confined_structural_blockers_are_opaque_and_recover_from_real_materialization() {
        use std::os::unix::fs::FileTypeExt;

        let temp = TempDir::new().expect("confined blocker recovery fixture");
        let root = temp.path().join("project");
        let theme_parent = root.join("themes");
        let live = theme_parent.join("live");
        fs::create_dir_all(&live).expect("create authored theme directory");
        let stylesheet = live.join("style.css");
        fs::write(&stylesheet, b"body { color: navy; }\n").expect("write valid stylesheet");
        let policy = test_policy(&temp.path().join("preview"), None).unwrap();
        let request = crate::input::ConfinedInput {
            root: root.clone(),
            relative: PathBuf::from("themes/live/style.css"),
        };
        let declarations = InputDeclarations {
            confined: BTreeSet::from([request.clone()]),
            ..InputDeclarations::default()
        };
        let valid = materialize_input_graph(&policy, declarations.clone(), declarations.clone())
            .expect("materialize valid confined input");
        assert!(
            valid.measurements[&RequestKey::Confined(request.clone())].nodes[&stylesheet]
                .content_sha256
                .is_some()
        );

        let retired_dir = theme_parent.join("live.saved");
        fs::rename(&live, &retired_dir).expect("preserve old directory outside blocked spelling");
        fs::write(&live, b"regular file blocker").expect("replace directory with a real file");
        let blocked = materialize_input_graph(&policy, declarations.clone(), declarations.clone())
            .expect("materialize recoverable intermediate-file failure");
        let blocked_measurement = &blocked.measurements[&RequestKey::Confined(request.clone())];
        let blocker = &blocked_measurement.nodes[&live];
        assert_eq!(blocker.kind, super::NodeKind::RegularFile);
        assert_eq!(blocker.canonical, None);
        assert_eq!(blocker.content_sha256, None);
        assert!(blocked_measurement.errors.contains_key(&live));
        assert!(!blocked.files.contains(&stylesheet));
        assert!(
            !blocked
                .watch_dirs
                .contains_key(&live.canonicalize().unwrap())
        );
        assert!(
            blocked
                .watch_dirs
                .contains_key(&theme_parent.canonicalize().unwrap())
        );

        fs::remove_file(&live).expect("remove intermediate file blocker");
        fs::rename(&retired_dir, &live).expect("restore authored theme directory");
        fs::write(&stylesheet, b"body { color: teal; }\n").expect("edit repaired stylesheet");
        let repaired = materialize_input_graph(&policy, declarations.clone(), declarations)
            .expect("materialize repaired confined input");
        assert!(measurement_changed(&blocked, &repaired));
        assert!(
            repaired.measurements[&RequestKey::Confined(request)].nodes[&stylesheet]
                .content_sha256
                .is_some()
        );

        let terminal_dir = theme_parent.join("terminal");
        fs::create_dir(&terminal_dir).expect("create unsupported terminal directory");
        let terminal_request = crate::input::ConfinedInput {
            root: root.clone(),
            relative: PathBuf::from("themes/terminal"),
        };
        let terminal_declarations = InputDeclarations {
            confined: BTreeSet::from([terminal_request.clone()]),
            ..InputDeclarations::default()
        };
        let terminal = materialize_input_graph(
            &policy,
            terminal_declarations.clone(),
            terminal_declarations.clone(),
        )
        .unwrap();
        let terminal_measurement = &terminal.measurements[&RequestKey::Confined(terminal_request)];
        assert_eq!(
            terminal_measurement.nodes[&terminal_dir].kind,
            super::NodeKind::Directory
        );
        assert_eq!(terminal_measurement.nodes[&terminal_dir].canonical, None);
        assert_eq!(
            terminal_measurement.nodes[&terminal_dir].content_sha256,
            None
        );
        assert!(
            !terminal
                .watch_dirs
                .contains_key(&terminal_dir.canonicalize().unwrap())
        );

        let fifo = theme_parent.join("fifo.css");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("create actual terminal FIFO");
        assert!(status.success());
        assert!(fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());
        let fifo_request = crate::input::ConfinedInput {
            root,
            relative: PathBuf::from("themes/fifo.css"),
        };
        let fifo_declarations = InputDeclarations {
            confined: BTreeSet::from([fifo_request.clone()]),
            ..InputDeclarations::default()
        };
        let fifo_graph =
            materialize_input_graph(&policy, fifo_declarations.clone(), fifo_declarations).unwrap();
        let fifo_measurement = &fifo_graph.measurements[&RequestKey::Confined(fifo_request)];
        assert_eq!(fifo_measurement.nodes[&fifo].kind, super::NodeKind::Other);
        assert_eq!(fifo_measurement.nodes[&fifo].canonical, None);
        assert_eq!(fifo_measurement.nodes[&fifo].content_sha256, None);
    }

    #[cfg(unix)]
    #[test]
    fn materialized_last_good_descendants_stop_at_a_new_forbidden_ancestor_link() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().expect("retained declaration fixture");
        let project = temp.path().join("project");
        let outside = temp.path().join("outside-theme");
        fs::create_dir_all(project.join("themes")).expect("create project theme parent");
        fs::create_dir(&outside).expect("create outside target");
        fs::write(outside.join("manifest.json"), b"outside manifest")
            .expect("write outside theme manifest");
        fs::write(outside.join("site.css"), b"outside stylesheet")
            .expect("write outside stylesheet");
        let forbidden_ancestor = project.join("themes/live");
        symlink(&outside, &forbidden_ancestor).expect("retarget retained theme ancestor");

        let declarations = crate::input::InputDeclarations {
            confined: BTreeSet::from([
                crate::input::ConfinedInput {
                    root: project.clone(),
                    relative: PathBuf::from("themes/live/manifest.json"),
                },
                crate::input::ConfinedInput {
                    root: project.clone(),
                    relative: PathBuf::from("themes/live/site.css"),
                },
            ]),
            ..crate::input::InputDeclarations::default()
        };
        let build = crate::BuildOptions::new(
            project.join("config.json"),
            temp.path().join("preview-output"),
        );
        let policy = test_policy(&build.output, None).expect("build protected policy");
        let graph = super::materialize_input_graph(&policy, declarations.clone(), declarations)
            .expect("materialize retained typed inputs");
        assert!(graph.files.contains(&forbidden_ancestor));
        assert!(graph.no_follow.contains(&forbidden_ancestor));
        assert!(!graph.files.contains(&outside.join("manifest.json")));
        assert!(!graph.files.contains(&outside.join("site.css")));
        assert!(
            !graph
                .watch_dirs
                .contains_key(&outside.canonicalize().unwrap())
        );
        assert!(
            graph
                .watch_dirs
                .contains_key(&project.join("themes").canonicalize().unwrap())
        );
    }

    #[test]
    fn built_in_theme_preview_inputs_are_compiled_and_have_no_filesystem_paths() {
        let root = TempDir::new().expect("theme preview input fixture");
        let selection: crate::theme::ThemeSelection =
            serde_json::from_str(r#"{"source":{"builtin":"neutral-example"}}"#)
                .expect("parse built-in theme selection");
        assert!(
            selection
                .preview_inputs_with_policy(root.path(), None)
                .expect("built-in input discovery")
                .is_empty()
        );

        let catalog: crate::theme::ThemeSelection = serde_json::from_str(
            r#"{"catalog":[{"builtin":"fumadocs"},{"builtin":"neutral-example"}],"deploy":{"dark":"fumadocs","light":"neutral-example"}}"#,
        )
        .expect("parse built-in theme catalog");
        assert!(
            catalog
                .preview_inputs_with_policy(root.path(), None)
                .expect("built-in catalog discovery")
                .is_empty()
        );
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
            selection
                .preview_inputs_with_policy(root.path(), None)
                .expect("typed manifest discovery"),
            vec![crate::input::ConfinedInput {
                root: root.path().to_path_buf(),
                relative: PathBuf::from("themes/theme.json"),
            }],
            "invalid typed manifest retains only itself for repair"
        );
    }

    #[test]
    fn selected_showcase_central_theme_keeps_confined_asset_roles() {
        let temp = TempDir::new().expect("central showcase fixture");
        let project = temp.path().join("project");
        copy_tree(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
            &project,
        )
        .expect("copy real selected showcase site");
        let theme_dir = project.join("themes/central");
        fs::create_dir_all(&theme_dir).expect("create central theme input tree");
        fs::write(theme_dir.join("overrides.css"), "/* central theme */\n")
            .expect("write central theme stylesheet");
        fs::write(theme_dir.join("mark.txt"), "central theme asset")
            .expect("write central theme asset");
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("theme/profiles/pacific/fonts/red-hat-display.ttf"),
            theme_dir.join("heading.ttf"),
        )
        .expect("copy real bundled font into central theme");
        let theme_manifest = theme_dir.join("theme.json");
        fs::write(
            &theme_manifest,
            serde_json::to_vec_pretty(&serde_json::json!({
                "version": 1,
                "id": "central-theme",
                "extends": "fumadocs",
                "stylesheet": "overrides.css",
                "assets": [{"source": "mark.txt", "target": "images/mark.txt"}],
                "font_faces": [{
                    "id": "central-heading",
                    "source": "heading.ttf",
                    "weight": [400, 400],
                    "style": "normal"
                }],
                "defaults": {"fonts": {
                    "heading": {"face": "central-heading", "families": ["Arial"], "generic": "serif"}
                }},
                "variants": [
                    {"id": "central-night", "label": "Central Night", "scheme": "dark", "colors": {}},
                    {"id": "central-day", "label": "Central Day", "scheme": "light", "colors": {}}
                ]
            }))
            .expect("encode central theme manifest"),
        )
        .expect("write central theme manifest");

        let showcase_manifest = project.join("showcase.json");
        fs::write(
            &showcase_manifest,
            serde_json::to_vec_pretty(&serde_json::json!({
                "version": 1,
                "docs": {"site": "observatory", "route": "/", "label": "Docs"},
                "categories": [{"id": "sites", "label": "Sites", "site": "observatory", "route": "/"}],
                "sites": [{
                    "id": "observatory",
                    "label": "Observatory",
                    "config": "config.json",
                    "mount": "/observatory",
                    "entry_route": "/",
                    "category": "sites"
                }],
                "theme": {
                    "catalog": [{"file": "themes/central/theme.json"}],
                    "deploy": {"dark": "central-night", "light": "central-day"}
                },
                "theme_scope": "showcase-live"
            }))
            .expect("encode central showcase manifest"),
        )
        .expect("write central showcase manifest");

        let build = BuildOptions::new(
            project.join("config.json"),
            temp.path().join("preview-output"),
        );
        let generation =
            crate::GenerationOptions::default().with_showcase(crate::showcase::ShowcaseOptions {
                manifest: showcase_manifest.clone(),
                site: "observatory".to_owned(),
            });
        let policy = test_policy(&build.output, None).expect("create protected-input policy");
        let canonical_project = project.canonicalize().expect("canonical showcase root");
        let declarations = discover_input_declarations(&build, None, &generation, &policy)
            .expect("discover valid central showcase theme inputs");
        let expected = [
            "themes/central/theme.json",
            "themes/central/overrides.css",
            "themes/central/mark.txt",
            "themes/central/heading.ttf",
        ];
        for relative in expected {
            assert!(
                declarations
                    .confined
                    .contains(&crate::input::ConfinedInput {
                        root: canonical_project.clone(),
                        relative: PathBuf::from(relative),
                    }),
                "central theme discovery retains the confined role for {relative}: {:?}",
                declarations.confined
            );
        }
        assert!(declarations.allowed.contains(&showcase_manifest));

        fs::write(
            &theme_manifest,
            br#"{"version":1,"id":"central-theme","extends":"fumadocs","stylesheet":"../outside.css"}"#,
        )
        .expect("replace central manifest with invalid escaped child");
        let repaired_discovery = discover_input_declarations(&build, None, &generation, &policy)
            .expect("invalid central child path is recoverable discovery state");
        assert!(
            repaired_discovery
                .confined
                .contains(&crate::input::ConfinedInput {
                    root: canonical_project,
                    relative: PathBuf::from("themes/central/theme.json"),
                })
        );
        assert!(
            !repaired_discovery
                .confined
                .iter()
                .any(|input| { input.relative.as_path() == Path::new("themes/outside.css") })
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
        let error = output::validate_asset_output_boundary(&resolved, &assets)
            .expect_err("overlapping output is refused");
        assert!(error.to_string().contains("overlap"));
        assert!(!assets.join("new-parent").exists());

        let work = temp.path().join("work");
        fs::create_dir(&work).expect("create existing work directory");
        let ordinary = output::resolve_prospective(&work.join("..").join("preview"))
            .expect("existing work/.. output path resolves through OS ancestor");
        assert_eq!(
            ordinary,
            temp.path().canonicalize().unwrap().join("preview")
        );

        let regular = temp.path().join("regular-file");
        fs::write(&regular, b"file blocks parent traversal").unwrap();
        let invalid = regular.join("..").join("output");
        assert!(output::resolve_prospective(&invalid).is_err());
        assert!(!temp.path().join("output").exists());
    }
}
