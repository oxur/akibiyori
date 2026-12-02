use std::error::Error;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::inputs::{self, Fingerprint};
use crate::process::{self, OwnedChild};
use crate::proxy::{Backend, Proxy};

pub(crate) type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Debug)]
struct StartFailure {
    message: String,
    cleanup_confirmed: bool,
}

impl std::fmt::Display for StartFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for StartFailure {}

const POLL_INTERVAL: Duration = Duration::from_millis(500);
const START_TIMEOUT: Duration = Duration::from_secs(90);
const COMPILED_INPUT_POLL: Duration = Duration::from_secs(1);

struct CompiledInputWatch {
    repo: PathBuf,
    baseline: Fingerprint,
    last_poll: Instant,
    changed: bool,
}

impl CompiledInputWatch {
    fn new(repo: &Path, baseline: Fingerprint) -> Self {
        Self {
            repo: repo.to_owned(),
            baseline,
            last_poll: Instant::now(),
            changed: false,
        }
    }

    fn poll_if_due(&mut self) {
        if self.last_poll.elapsed() >= COMPILED_INPUT_POLL {
            self.observe_now();
        }
    }

    fn observe_now(&mut self) {
        self.last_poll = Instant::now();
        if inputs::compiled(&self.repo) != self.baseline {
            self.changed = true;
        }
    }
}

#[derive(Clone, Debug)]
pub struct Options {
    pub(crate) repo: PathBuf,
    pub(crate) manifest: Option<PathBuf>,
    pub(crate) config: Option<PathBuf>,
    pub(crate) prefix: String,
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) expected_sites: Vec<String>,
    pub(crate) cobalt: String,
    pub(crate) pagefind: String,
    pub(crate) supervisor_target: PathBuf,
    pub(crate) engine_target: PathBuf,
    pub(crate) cargo: PathBuf,
}

impl Options {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        repo: PathBuf,
        manifest: Option<PathBuf>,
        config: Option<PathBuf>,
        prefix: String,
        host: String,
        port: u16,
        expected_sites: Vec<String>,
        cobalt: String,
        pagefind: String,
        supervisor_target: PathBuf,
        engine_target: PathBuf,
        cwd: PathBuf,
    ) -> Result<Self> {
        if manifest.is_some() == config.is_some() {
            return Err("exactly one of --manifest or --config is required".into());
        }
        let repo = absolute(&cwd, &repo);
        let repo = repo.canonicalize()?;
        let manifest = manifest.map(|path| absolute(&repo, &path));
        let config = config.map(|path| absolute(&repo, &path));
        let supervisor_target = absolute(&cwd, &supervisor_target);
        let engine_target = absolute(&cwd, &engine_target);
        if supervisor_target.starts_with(&engine_target)
            || engine_target.starts_with(&supervisor_target)
        {
            return Err(
                "supervisor and engine targets must be separate, non-nested directories".into(),
            );
        }
        let _ip: IpAddr = host.parse()?;
        Ok(Self {
            repo,
            manifest,
            config,
            prefix,
            host,
            port,
            expected_sites,
            cobalt,
            pagefind,
            supervisor_target,
            engine_target,
            cargo: std::env::var_os("CARGO")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("cargo")),
        })
    }

    pub fn with_cargo(mut self, cargo: PathBuf) -> Self {
        self.cargo = cargo;
        self
    }
}

fn absolute(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_owned()
    } else {
        base.join(path)
    }
}

#[derive(Clone, Debug)]
pub enum RunEvent {
    Ready {
        url: String,
        pid: u32,
        backend: SocketAddr,
        executable: PathBuf,
    },
    Building,
    CargoStarted {
        pid: u32,
        at: Instant,
    },
    CargoFinished {
        pid: u32,
        success: bool,
        at: Instant,
    },
    BuildFailed {
        message: String,
    },
    Starting {
        pid: u32,
        at: Instant,
    },
    StartFailed {
        message: String,
    },
    Rebuilt,
    Stopped {
        message: String,
    },
}

struct Instance {
    directory: PathBuf,
    executable: PathBuf,
    child: OwnedChild,
    backend: Arc<Backend>,
    fingerprint: Fingerprint,
    cleaned: bool,
}

impl Instance {
    fn cleanup(&mut self) -> Result<()> {
        if self.cleaned {
            return Ok(());
        }
        self.backend.retire();
        self.child.terminate()?;
        remove_owned_instance(&self.directory)?;
        self.cleaned = true;
        Ok(())
    }

    fn stop(mut self) -> Result<()> {
        self.cleanup()
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup() {
            eprintln!(
                "could not confirm preview cleanup; retained {}: {error}",
                self.directory.display()
            );
        }
    }
}

struct PendingImage {
    directory: PathBuf,
    executable: PathBuf,
    fingerprint: Fingerprint,
    owns_slot: bool,
}

impl PendingImage {
    fn cleanup(&mut self) -> Result<()> {
        if self.owns_slot {
            remove_owned_instance(&self.directory)?;
            self.owns_slot = false;
        }
        Ok(())
    }
}

impl Drop for PendingImage {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup() {
            eprintln!(
                "could not remove owned pending preview slot {}; retained: {error}",
                self.directory.display()
            );
        }
    }
}

pub fn run<F>(options: Options, stopping: Arc<AtomicBool>, mut event: F) -> Result<()>
where
    F: FnMut(RunEvent),
{
    ensure_managed_root(&options.supervisor_target)?;
    ensure_real_directory_chain(&options.engine_target)?;
    let front_ip: IpAddr = options.host.parse()?;
    let mut proxy = Proxy::bind(SocketAddr::new(front_ip, options.port))?;
    let front_address = proxy.local_addr()?;
    proxy.start()?;

    let mut active = loop {
        if stopping.load(Ordering::Acquire) {
            proxy.shutdown();
            return Ok(());
        }
        let compiled = inputs::compiled(&options.repo);
        if !compiled.errors.is_empty() {
            proxy.shutdown();
            return Err(format!(
                "cannot inspect compile inputs (snapshot {:016x}): {}",
                compiled.digest,
                compiled.errors.join("; ")
            )
            .into());
        }
        event(RunEvent::Building);
        let instance_dir = create_instance_dir(&options.supervisor_target)?;
        let executable = instance_dir.join(executable_name());
        let mut input_watch = CompiledInputWatch::new(&options.repo, compiled.clone());
        if let Err(error) = compile_image(
            &options,
            &stopping,
            &executable,
            &mut event,
            &mut input_watch,
        ) {
            input_watch.observe_now();
            if input_watch.changed || inputs::compiled(&options.repo) != compiled {
                remove_owned_instance(&instance_dir)?;
                continue;
            }
            remove_owned_instance(&instance_dir)?;
            proxy.shutdown();
            return Err(format!("initial Akibiyori build failed: {error}").into());
        }
        input_watch.observe_now();
        if input_watch.changed || inputs::compiled(&options.repo) != compiled {
            remove_owned_instance(&instance_dir)?;
            continue;
        }
        let candidate = match start_instance(
            &options,
            &executable,
            &instance_dir,
            compiled.clone(),
            &mut event,
            &stopping,
            &mut input_watch,
        ) {
            Ok(candidate) => candidate,
            Err(error) => {
                input_watch.observe_now();
                if error.cleanup_confirmed
                    && (input_watch.changed || inputs::compiled(&options.repo) != compiled)
                {
                    remove_owned_instance(&instance_dir)?;
                    continue;
                }
                if error.cleanup_confirmed {
                    remove_owned_instance(&instance_dir)?;
                } else {
                    eprintln!(
                        "preview startup cleanup unresolved; retained {}",
                        instance_dir.display()
                    );
                }
                proxy.shutdown();
                return Err(format!("initial Akibiyori preview failed: {error}").into());
            }
        };
        input_watch.observe_now();
        if input_watch.changed || inputs::compiled(&options.repo) != candidate.fingerprint {
            candidate.stop()?;
            continue;
        }
        break candidate;
    };
    proxy.publish(Arc::clone(&active.backend));
    event(RunEvent::Ready {
        url: front_url(&front_address, &active.backend)?,
        pid: active.child.pid,
        backend: active.backend.address(),
        executable: active.executable.clone(),
    });

    let selected = options.manifest.as_deref().or(options.config.as_deref());
    let mut runtime = inputs::runtime(&options.repo, selected);
    if !runtime.errors.is_empty() {
        event(RunEvent::StartFailed {
            message: format!(
                "cannot inspect runtime retry inputs: {}",
                runtime.errors.join("; ")
            ),
        });
    }
    let mut attempted = active.fingerprint.clone();
    let mut pending_candidate: Option<PendingImage> = None;
    let mut pending_restore: Option<PendingImage> = None;
    let mut pending_start_ready = false;
    let mut restart_attempted = false;
    let mut active_alive = true;
    let mut force_compilation = false;

    while !stopping.load(Ordering::Acquire) {
        let observed = inputs::compiled(&options.repo);
        if observed != attempted || force_compilation {
            let current = observed.clone();
            if !current.errors.is_empty() {
                force_compilation = false;
                attempted = current.clone();
                event(RunEvent::BuildFailed {
                    message: format!(
                        "cannot inspect compile inputs (snapshot {:016x}): {}",
                        current.digest,
                        current.errors.join("; ")
                    ),
                });
                continue;
            }
            force_compilation = false;
            event(RunEvent::Building);
            if let Some(mut stale) = pending_candidate.take() {
                stale.cleanup()?;
            }
            let dir = create_instance_dir(&options.supervisor_target)?;
            let executable = dir.join(executable_name());
            let mut input_watch = CompiledInputWatch::new(&options.repo, current.clone());
            match compile_image(
                &options,
                &stopping,
                &executable,
                &mut event,
                &mut input_watch,
            ) {
                Ok(()) => {
                    input_watch.observe_now();
                    let latest = inputs::compiled(&options.repo);
                    if input_watch.changed || latest != current {
                        remove_owned_instance(&dir)?;
                        force_compilation = true;
                        continue;
                    }
                    attempted = current.clone();
                    pending_candidate = Some(PendingImage {
                        directory: dir,
                        executable,
                        fingerprint: attempted.clone(),
                        owns_slot: true,
                    });
                    pending_start_ready = true;
                }
                Err(error) => {
                    input_watch.observe_now();
                    if input_watch.changed || inputs::compiled(&options.repo) != current {
                        remove_owned_instance(&dir)?;
                        attempted = current.clone();
                        force_compilation = true;
                        continue;
                    }
                    remove_owned_instance(&dir)?;
                    attempted = current.clone();
                    event(RunEvent::BuildFailed {
                        message: error.to_string(),
                    });
                    continue;
                }
            }
        }

        let candidate_to_start = if pending_start_ready {
            pending_start_ready = false;
            pending_candidate
                .take()
                .map(|image| (image, true))
                .or_else(|| pending_restore.take().map(|image| (image, false)))
        } else {
            None
        };
        if let Some((mut image, is_fresh_build)) = candidate_to_start {
            if is_fresh_build && inputs::compiled(&options.repo) != image.fingerprint {
                image.cleanup()?;
                force_compilation = true;
                continue;
            }
            let watch_baseline = if is_fresh_build {
                image.fingerprint.clone()
            } else {
                attempted.clone()
            };
            let mut input_watch = CompiledInputWatch::new(&options.repo, watch_baseline);
            match start_instance(
                &options,
                &image.executable,
                &image.directory,
                image.fingerprint.clone(),
                &mut event,
                &stopping,
                &mut input_watch,
            ) {
                Ok(replacement) => {
                    image.owns_slot = false;
                    input_watch.observe_now();
                    if is_fresh_build
                        && (input_watch.changed
                            || inputs::compiled(&options.repo) != replacement.fingerprint)
                    {
                        replacement.stop()?;
                        force_compilation = true;
                        continue;
                    }
                    if !is_fresh_build && input_watch.changed {
                        force_compilation = true;
                    }
                    let old = std::mem::replace(&mut active, replacement);
                    proxy.publish(Arc::clone(&active.backend));
                    old.stop()?;
                    active_alive = true;
                    if is_fresh_build {
                        restart_attempted = false;
                        if let Some(mut restored) = pending_restore.take() {
                            restored.cleanup()?;
                        }
                    }
                    event(RunEvent::Rebuilt);
                    event(RunEvent::Ready {
                        url: front_url(&front_address, &active.backend)?,
                        pid: active.child.pid,
                        backend: active.backend.address(),
                        executable: active.executable.clone(),
                    });
                }
                Err(error) => {
                    input_watch.observe_now();
                    if input_watch.changed {
                        force_compilation = true;
                    }
                    if !error.cleanup_confirmed {
                        image.owns_slot = false;
                        return Err(format!(
                            "replacement startup cleanup unresolved; retained {}: {error}",
                            image.directory.display()
                        )
                        .into());
                    }
                    event(RunEvent::StartFailed {
                        message: error.to_string(),
                    });
                    // Keep the successfully compiled image for an authored-input retry.
                    if is_fresh_build {
                        pending_candidate = Some(image);
                    } else {
                        pending_restore = Some(image);
                    }
                }
            }
        }

        if active.child.output.overflowed() {
            return Err("active preview event stream exceeded its bounded queue".into());
        }
        let active_rebuilt = active.child.output.take_rebuilt();
        if active_rebuilt {
            event(RunEvent::Rebuilt);
        }
        if active_alive && let Some(status) = active.child.try_wait()? {
            proxy.clear();
            active.backend.retire();
            active_alive = false;
            event(RunEvent::Stopped {
                message: format!("active preview exited with {status}"),
            });
            if !restart_attempted && pending_restore.is_none() {
                restart_attempted = true;
                // The same immutable executable is restarted once, with its own output slot.
                let mut restore = copy_restore_image(&active, &options.supervisor_target)?;
                let mut input_watch = CompiledInputWatch::new(&options.repo, attempted.clone());
                match start_instance(
                    &options,
                    &restore.executable,
                    &restore.directory,
                    active.fingerprint.clone(),
                    &mut event,
                    &stopping,
                    &mut input_watch,
                ) {
                    Ok(replacement) => {
                        input_watch.observe_now();
                        if input_watch.changed {
                            force_compilation = true;
                        }
                        restore.owns_slot = false;
                        let old = std::mem::replace(&mut active, replacement);
                        proxy.publish(Arc::clone(&active.backend));
                        old.stop()?;
                        active_alive = true;
                        event(RunEvent::Ready {
                            url: front_url(&front_address, &active.backend)?,
                            pid: active.child.pid,
                            backend: active.backend.address(),
                            executable: active.executable.clone(),
                        });
                    }
                    Err(error) => {
                        input_watch.observe_now();
                        if input_watch.changed {
                            force_compilation = true;
                        }
                        if !error.cleanup_confirmed {
                            restore.owns_slot = false;
                            return Err(format!(
                                "restart cleanup unresolved; retained {}: {error}",
                                restore.directory.display()
                            )
                            .into());
                        }
                        pending_restore = Some(restore);
                        event(RunEvent::StartFailed {
                            message: error.to_string(),
                        });
                    }
                }
            } else if pending_restore.is_none() {
                pending_restore = Some(copy_restore_image(&active, &options.supervisor_target)?);
                event(RunEvent::StartFailed {
                    message: "unexpected exit recovery is waiting for a runtime input change"
                        .to_owned(),
                });
            }
        }

        let next_runtime = inputs::runtime(&options.repo, selected);
        if next_runtime != runtime {
            runtime = next_runtime;
            if runtime.errors.is_empty() {
                pending_start_ready = pending_candidate.is_some() || pending_restore.is_some();
            } else {
                pending_start_ready = false;
                event(RunEvent::StartFailed {
                    message: format!(
                        "cannot inspect runtime retry inputs: {}",
                        runtime.errors.join("; ")
                    ),
                });
            }
        } else if active_alive && active_rebuilt && pending_candidate.is_some() {
            // The real CLI watches declared runtime inputs beyond this finite
            // snapshot; its own rebuild can therefore release a pending image.
            pending_start_ready = true;
        }
        thread::sleep(POLL_INTERVAL);
    }

    proxy.shutdown();
    active.stop()?;
    if let Some(mut image) = pending_candidate {
        image.cleanup()?;
    }
    if let Some(mut image) = pending_restore {
        image.cleanup()?;
    }
    Ok(())
}

fn compile_image<F>(
    options: &Options,
    stopping: &AtomicBool,
    destination: &Path,
    event: &mut F,
    input_watch: &mut CompiledInputWatch,
) -> Result<()>
where
    F: FnMut(RunEvent),
{
    let mut pid = None;
    let result = process::build(
        options,
        stopping,
        destination,
        |child_pid| {
            pid = Some(child_pid);
            event(RunEvent::CargoStarted {
                pid: child_pid,
                at: Instant::now(),
            });
        },
        || input_watch.poll_if_due(),
    );
    if let Some(pid) = pid {
        event(RunEvent::CargoFinished {
            pid,
            success: result.is_ok(),
            at: Instant::now(),
        });
    }
    result
}

fn copy_restore_image(active: &Instance, supervisor_target: &Path) -> Result<PendingImage> {
    let directory = create_instance_dir(supervisor_target)?;
    let executable = directory.join(executable_name());
    if let Err(error) = std::fs::copy(&active.executable, &executable) {
        let cleanup = remove_owned_instance(&directory);
        return Err(format!(
            "could not retain last-good preview executable: {error}; cleanup: {cleanup:?}"
        )
        .into());
    }
    Ok(PendingImage {
        directory,
        executable,
        fingerprint: active.fingerprint.clone(),
        owns_slot: true,
    })
}

fn create_instance_dir(root: &Path) -> Result<PathBuf> {
    let instances = root.join("instances");
    match std::fs::symlink_metadata(&instances) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => {
            return Err(format!(
                "refusing non-directory or symlink path {}",
                instances.display()
            )
            .into());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir(&instances)?
        }
        Err(error) => return Err(error.into()),
    }
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    for suffix in 0..100_u8 {
        let path = instances.join(format!("{}-{suffix}", stamp));
        match std::fs::create_dir(&path) {
            Ok(()) => {
                let marker = path.join(".akibiyori-preview-owned");
                if let Err(error) = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&marker)
                    .and_then(|mut file| {
                        std::io::Write::write_all(&mut file, b"akibiyori-preview-v1\n")
                    })
                {
                    let _ = std::fs::remove_dir(&path);
                    return Err(error.into());
                }
                return Ok(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err("could not allocate a fresh preview instance directory".into())
}

fn remove_owned_instance(path: &Path) -> Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(format!(
            "refusing to remove non-directory or symlink {}",
            path.display()
        )
        .into());
    }
    let marker = path.join(".akibiyori-preview-owned");
    let marker_metadata = std::fs::symlink_metadata(&marker)?;
    if !marker_metadata.is_file()
        || marker_metadata.file_type().is_symlink()
        || std::fs::read(&marker)? != b"akibiyori-preview-v1\n"
    {
        return Err(format!(
            "refusing to remove unmarked preview slot {}",
            path.display()
        )
        .into());
    }
    std::fs::remove_dir_all(path)?;
    Ok(())
}

fn ensure_real_directory_chain(path: &Path) -> Result<()> {
    let mut cursor = PathBuf::new();
    for component in path.components() {
        cursor.push(component);
        match std::fs::symlink_metadata(&cursor) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
            Ok(_) => {
                return Err(format!(
                    "refusing non-directory or symlink path {}",
                    cursor.display()
                )
                .into());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&cursor)?
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn ensure_managed_root(path: &Path) -> Result<()> {
    ensure_real_directory_chain(path)?;
    const MARKER: &str = ".akibiyori-preview-root-owned";
    const CONTENT: &[u8] = b"akibiyori-preview-root-v1\n";
    let marker = path.join(MARKER);
    match std::fs::symlink_metadata(&marker) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
            if std::fs::read(&marker)? != CONTENT {
                return Err(format!("invalid ownership marker at {}", marker.display()).into());
            }
            Ok(())
        }
        Ok(_) => Err(format!("refusing invalid ownership marker at {}", marker.display()).into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if std::fs::read_dir(path)?.next().is_some() {
                return Err(format!(
                    "refusing unmarked nonempty supervisor target {}",
                    path.display()
                )
                .into());
            }
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&marker)?;
            std::io::Write::write_all(&mut file, CONTENT)?;
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

struct OutputSlot {
    path: PathBuf,
    keep: bool,
}

impl OutputSlot {
    fn create(instance: &Path) -> Result<Self> {
        let parent = instance.join("outputs");
        std::fs::create_dir_all(&parent)?;
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        for suffix in 0..100_u8 {
            let path = parent.join(format!("{stamp}-{suffix}"));
            match std::fs::create_dir(&path) {
                Ok(()) => {
                    let marker = path.join(".akibiyori-output-owned");
                    if let Err(error) = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&marker)
                        .and_then(|mut file| {
                            std::io::Write::write_all(&mut file, b"akibiyori-output-v1\n")
                        })
                    {
                        let _ = std::fs::remove_dir(&path);
                        return Err(error.into());
                    }
                    return Ok(Self { path, keep: false });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Err("could not allocate a fresh child output slot".into())
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for OutputSlot {
    fn drop(&mut self) {
        if !self.keep
            && std::fs::read(self.path.join(".akibiyori-output-owned"))
                .ok()
                .as_deref()
                == Some(b"akibiyori-output-v1\n")
        {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

fn executable_name() -> &'static str {
    if cfg!(windows) {
        "akibiyori.exe"
    } else {
        "akibiyori"
    }
}

fn start_instance<F>(
    options: &Options,
    executable: &Path,
    directory: &Path,
    fingerprint: Fingerprint,
    event: &mut F,
    stopping: &AtomicBool,
    input_watch: &mut CompiledInputWatch,
) -> std::result::Result<Instance, StartFailure>
where
    F: FnMut(RunEvent),
{
    let mut output = OutputSlot::create(directory).map_err(|error| StartFailure {
        message: error.to_string(),
        cleanup_confirmed: true,
    })?;
    let child_output = output.path().join("preview");
    let mut child = match process::spawn_cli(options, executable, &child_output) {
        Ok(child) => child,
        Err(error) => {
            let cleanup_confirmed = error
                .downcast_ref::<process::SpawnFailure>()
                .is_none_or(|failure| failure.cleanup_confirmed);
            if !cleanup_confirmed {
                output.keep = true;
            }
            return Err(StartFailure {
                message: error.to_string(),
                cleanup_confirmed,
            });
        }
    };
    event(RunEvent::Starting {
        pid: child.pid,
        at: Instant::now(),
    });
    let started = Instant::now();
    let (address, ready_path) = loop {
        input_watch.poll_if_due();
        if stopping.load(Ordering::Acquire) {
            return Err(fail_start(
                child,
                &mut output,
                "shutdown requested before preview was ready",
            ));
        }
        if started.elapsed() > START_TIMEOUT {
            return Err(fail_start(
                child,
                &mut output,
                "preview did not report Ready within 90 seconds",
            ));
        }
        if child.output.overflowed() {
            return Err(fail_start(
                child,
                &mut output,
                "preview stdout exceeded the bounded event queue",
            ));
        }
        match child
            .output
            .receiver()
            .recv_timeout(Duration::from_millis(100))
        {
            Ok(line) => match ready_address(&line) {
                Ok(Some(endpoint)) => break endpoint,
                Ok(None) => {}
                Err(error) => return Err(fail_start(child, &mut output, &error.to_string())),
            },
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => match child.try_wait() {
                Ok(Some(status)) => {
                    return Err(StartFailure {
                        message: format!("preview exited before Ready: {status}"),
                        cleanup_confirmed: true,
                    });
                }
                Ok(None) => {}
                Err(error) => return Err(fail_start(child, &mut output, &error.to_string())),
            },
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(fail_start(
                    child,
                    &mut output,
                    "preview stdout closed before Ready",
                ));
            }
        }
    };
    let backend = Backend::new(address, ready_path);
    output.keep = true;
    Ok(Instance {
        directory: directory.to_owned(),
        executable: executable.to_owned(),
        child,
        backend,
        fingerprint,
        cleaned: false,
    })
}

fn fail_start(mut child: OwnedChild, output: &mut OutputSlot, message: &str) -> StartFailure {
    match child.terminate() {
        Ok(_) => StartFailure {
            message: message.to_owned(),
            cleanup_confirmed: true,
        },
        Err(error) => {
            output.keep = true;
            StartFailure {
                message: format!("{message}; child group cleanup failed: {error}"),
                cleanup_confirmed: false,
            }
        }
    }
}

fn ready_address(line: &str) -> Result<Option<(SocketAddr, String)>> {
    let Some(url) = line.trim().strip_prefix("preview ready: http://") else {
        return Ok(None);
    };
    let authority = url.split('/').next().unwrap_or_default();
    if authority.contains('@') {
        return Err("preview Ready URL contains credentials".into());
    }
    let address: SocketAddr = authority.parse()?;
    if !address.ip().is_loopback() || address.port() == 0 {
        return Err("preview Ready URL is not a nonzero loopback endpoint".into());
    }
    let path = url.strip_prefix(authority).unwrap_or_default();
    Ok(Some((
        address,
        if path.is_empty() {
            "/".to_owned()
        } else {
            path.to_owned()
        },
    )))
}

fn front_url(front: &SocketAddr, backend: &Backend) -> Result<String> {
    Ok(format!("http://{front}{}", backend.ready_path()))
}
