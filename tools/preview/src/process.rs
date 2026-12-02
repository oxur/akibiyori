use std::fs::{self, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use command_group::{CommandGroup, GroupChild};
use serde::Deserialize;

use crate::supervisor::{Options, Result};

const MAX_OUTPUT_LINE: usize = 1024 * 1024;
const REPOSITORY_OWNER_MARKER: &str = ".akibiyori-preview-repository-owner";
const REPOSITORY_OWNER_PREFIX: &[u8] = b"akibiyori-preview-repository-v1\n";

#[derive(Debug)]
pub(crate) struct SpawnFailure {
    pub(crate) message: String,
    pub(crate) cleanup_confirmed: bool,
}

impl std::fmt::Display for SpawnFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for SpawnFailure {}

pub(crate) struct OutputLines {
    receiver: Receiver<String>,
    join: Option<JoinHandle<()>>,
    overflowed: Arc<AtomicBool>,
    rebuilt: Arc<AtomicBool>,
}

#[derive(Clone, Copy)]
enum OutputKind {
    Cargo,
    Preview,
}

impl OutputLines {
    fn from_stdout(stdout: std::process::ChildStdout, kind: OutputKind) -> std::io::Result<Self> {
        let (sender, receiver) = mpsc::sync_channel(8);
        let overflowed = Arc::new(AtomicBool::new(false));
        let reader_overflow = Arc::clone(&overflowed);
        let rebuilt = Arc::new(AtomicBool::new(false));
        let reader_rebuilt = Arc::clone(&rebuilt);
        let join = thread::Builder::new().spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Ok(Some((line, complete))) = read_limited_line(&mut reader) {
                if !complete {
                    reader_overflow.store(true, Ordering::Release);
                    continue;
                }
                let line = String::from_utf8_lossy(&line).into_owned();
                let deliver = match kind {
                    OutputKind::Cargo => {
                        if let Some(rendered) = cargo_rendered_diagnostic(&line) {
                            use std::io::Write as _;
                            let _ = std::io::stderr().lock().write_all(rendered.as_bytes());
                            false
                        } else {
                            cargo_event_line(&line)
                        }
                    }
                    OutputKind::Preview if line.starts_with("preview rebuilt:") => {
                        reader_rebuilt.store(true, Ordering::Release);
                        false
                    }
                    OutputKind::Preview => line.starts_with("preview ready:"),
                };
                if deliver {
                    match sender.try_send(line) {
                        Ok(()) => {}
                        Err(TrySendError::Full(_)) => {
                            reader_overflow.store(true, Ordering::Release)
                        }
                        Err(TrySendError::Disconnected(_)) => break,
                    }
                }
            }
        })?;
        Ok(Self {
            receiver,
            join: Some(join),
            overflowed,
            rebuilt,
        })
    }

    pub(crate) fn receiver(&self) -> &Receiver<String> {
        &self.receiver
    }

    pub(crate) fn join(&mut self) -> Result<()> {
        if let Some(join) = self.join.take() {
            join.join().map_err(|_| "child stdout reader panicked")?;
        }
        Ok(())
    }

    pub(crate) fn overflowed(&self) -> bool {
        self.overflowed.load(Ordering::Acquire)
    }
    pub(crate) fn take_rebuilt(&self) -> bool {
        self.rebuilt.swap(false, Ordering::AcqRel)
    }
}

fn cargo_event_line(line: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return false;
    };
    if value.get("reason").and_then(serde_json::Value::as_str) == Some("build-finished") {
        return true;
    }
    value.get("reason").and_then(serde_json::Value::as_str) == Some("compiler-artifact")
        && value
            .get("target")
            .and_then(|target| target.get("name"))
            .and_then(serde_json::Value::as_str)
            == Some("akibiyori")
        && value
            .get("target")
            .and_then(|target| target.get("kind"))
            .and_then(serde_json::Value::as_array)
            .is_some_and(|kinds| kinds.iter().any(|kind| kind.as_str() == Some("bin")))
}

fn cargo_rendered_diagnostic(line: &str) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(line).ok()?;
    if value.get("reason").and_then(serde_json::Value::as_str) != Some("compiler-message") {
        return None;
    }
    value
        .get("message")?
        .get("rendered")?
        .as_str()
        .map(str::to_owned)
}

fn read_limited_line(reader: &mut impl BufRead) -> std::io::Result<Option<(Vec<u8>, bool)>> {
    let mut line = Vec::with_capacity(1024);
    let mut complete = true;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return if line.is_empty() {
                Ok(None)
            } else {
                Ok(Some((line, complete)))
            };
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let consumed = newline.map_or(available.len(), |index| index + 1);
        let room = MAX_OUTPUT_LINE.saturating_sub(line.len());
        let copied = consumed.min(room);
        line.extend_from_slice(&available[..copied]);
        if copied < consumed {
            complete = false;
        }
        reader.consume(consumed);
        if newline.is_some() {
            return Ok(Some((line, complete)));
        }
    }
}

pub(crate) struct OwnedChild {
    pub(crate) child: GroupChild,
    pub(crate) output: OutputLines,
    pub(crate) pid: u32,
    status: Option<std::process::ExitStatus>,
}

impl OwnedChild {
    pub(crate) fn terminate(&mut self) -> Result<std::process::ExitStatus> {
        if let Some(status) = self.status {
            self.output.join()?;
            return Ok(status);
        }
        if let Err(kill_error) = self.child.kill() {
            if let Some(status) = self.try_wait()? {
                return Ok(status);
            }
            return Err(format!("could not terminate child process group: {kill_error}").into());
        }
        let status = self.child.wait()?;
        self.status = Some(status);
        self.output.join()?;
        Ok(status)
    }

    pub(crate) fn try_wait(&mut self) -> Result<Option<std::process::ExitStatus>> {
        let status = self.child.try_wait()?;
        if let Some(status) = status {
            self.status = Some(status);
            self.output.join()?;
        }
        Ok(status)
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        if self.status.is_none() {
            let _ = self.terminate();
        }
    }
}

#[derive(Deserialize)]
struct CargoMessage {
    reason: Option<String>,
    target: Option<CargoTarget>,
    executable: Option<PathBuf>,
}

#[derive(Deserialize)]
struct CargoTarget {
    name: String,
    kind: Vec<String>,
}

pub(crate) fn build<F>(
    options: &Options,
    stopping: &AtomicBool,
    immutable_binary: &Path,
    on_started: F,
    mut on_poll: impl FnMut(),
) -> Result<()>
where
    F: FnOnce(u32),
{
    let target_metadata = fs::symlink_metadata(&options.engine_target)?;
    if !target_metadata.is_dir() || target_metadata.file_type().is_symlink() {
        return Err(format!(
            "refusing non-directory or symlink engine target {}",
            options.engine_target.display()
        )
        .into());
    }
    let lock_path = options.engine_target.join(".akibiyori-preview.lock");
    let lock = match fs::symlink_metadata(&lock_path) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
            OpenOptions::new().read(true).write(true).open(&lock_path)?
        }
        Ok(_) => {
            return Err(format!(
                "refusing non-file or symlink engine lock {}",
                lock_path.display()
            )
            .into());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&lock_path)
            {
                Ok(lock) => lock,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    open_existing_lock(&lock_path)?
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err(error) => return Err(error.into()),
    };
    loop {
        on_poll();
        if stopping.load(Ordering::Acquire) {
            return Err("shutdown requested while waiting for engine cache".into());
        }
        match lock.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(100)),
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }

    let engine_target = options.engine_target.canonicalize()?;
    let cargo_target = repository_target(&engine_target, &options.repo)?;

    let mut command = Command::new(&options.cargo);
    command
        .current_dir(&options.repo)
        .arg("build")
        .arg("--locked")
        .arg("--manifest-path")
        .arg(options.repo.join("Cargo.toml"))
        .arg("--bin")
        .arg("akibiyori")
        .arg("--message-format=json-render-diagnostics")
        .arg("--target-dir")
        .arg(&cargo_target)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = spawn_group(command, OutputKind::Cargo)?;
    on_started(child.pid);
    let mut artifact = None;
    'build: loop {
        on_poll();
        if stopping.load(Ordering::Acquire) {
            child.terminate()?;
            return Err("shutdown requested during Cargo build".into());
        }
        let line = match child
            .output
            .receiver()
            .recv_timeout(Duration::from_millis(100))
        {
            Ok(line) => line,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if child.output.overflowed() {
                    let _ = child.terminate()?;
                    return Err(
                        "Cargo artifact notification exceeded the bounded event queue".into(),
                    );
                }
                if let Some(status) = child.try_wait()? {
                    if !status.success() {
                        return Err(format!("Cargo build exited with {status}").into());
                    }
                    break;
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => loop {
                on_poll();
                if stopping.load(Ordering::Acquire) {
                    child.terminate()?;
                    return Err("shutdown requested while waiting for Cargo exit".into());
                }
                match child.try_wait()? {
                    Some(status) if status.success() => break 'build,
                    Some(status) => return Err(format!("Cargo build exited with {status}").into()),
                    None => thread::sleep(Duration::from_millis(100)),
                }
            },
        };
        if let Some(executable) = artifact_from_line(&line) {
            artifact = Some(executable);
        }
    }
    if child.output.overflowed() {
        return Err("Cargo artifact notification exceeded the bounded event queue".into());
    }
    let status = child.terminate()?;
    if !status.success() {
        return Err(format!("Cargo build exited with {status}").into());
    }
    while let Ok(line) = child.output.receiver().try_recv() {
        if let Some(executable) = artifact_from_line(&line) {
            artifact = Some(executable);
        }
    }
    let artifact = artifact.ok_or("Cargo succeeded without an akibiyori binary artifact")?;
    let artifact = if artifact.is_absolute() {
        artifact
    } else {
        options.repo.join(artifact)
    };
    let artifact_metadata = fs::symlink_metadata(&artifact)?;
    if !artifact_metadata.is_file() || artifact_metadata.file_type().is_symlink() {
        return Err(format!(
            "Cargo artifact is not a regular file: {}",
            artifact.display()
        )
        .into());
    }
    let artifact = artifact.canonicalize()?;
    if !artifact.starts_with(&cargo_target) {
        return Err(format!(
            "refusing Cargo artifact outside this repository's engine namespace (expected under {}, got {})",
            cargo_target.display(),
            artifact.display()
        )
        .into());
    }
    let mut source = fs::File::open(&artifact)?;
    let mut destination = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(immutable_binary)?;
    let copy_result = (|| -> std::io::Result<()> {
        std::io::copy(&mut source, &mut destination)?;
        destination.flush()?;
        destination.set_permissions(artifact_metadata.permissions())?;
        Ok(())
    })();
    if let Err(error) = copy_result {
        drop(destination);
        let _ = fs::remove_file(immutable_binary);
        return Err(error.into());
    }
    Ok(())
}

fn repository_target(engine_target: &Path, repo: &Path) -> Result<PathBuf> {
    let repository_bytes = repo.as_os_str().as_encoded_bytes();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    repository_bytes.hash(&mut hasher);
    let namespace = engine_target.join(format!("akibiyori-preview-repo-{:016x}", hasher.finish()));
    let marker = namespace.join(REPOSITORY_OWNER_MARKER);
    let mut expected_owner = REPOSITORY_OWNER_PREFIX.to_vec();
    expected_owner.extend_from_slice(repository_bytes);

    match fs::symlink_metadata(&namespace) {
        Ok(_) => validate_repository_target(&namespace, &marker, &expected_owner)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match fs::create_dir(&namespace) {
                Ok(()) => {
                    let mut owner = match OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&marker)
                    {
                        Ok(owner) => owner,
                        Err(error) => {
                            let cleanup = match fs::remove_dir(&namespace) {
                                Ok(()) => {
                                    "the newly created empty namespace was removed".to_owned()
                                }
                                Err(cleanup_error) => format!(
                                    "namespace retained at {} (empty-directory cleanup failed: {cleanup_error})",
                                    namespace.display()
                                ),
                            };
                            return Err(format!(
                                "could not create repository owner marker {}: {error}; {cleanup}",
                                marker.display()
                            )
                            .into());
                        }
                    };
                    if let Err(error) = owner.write_all(&expected_owner) {
                        return Err(format!(
                            "could not write repository owner marker {}; namespace retained at {}: {error}",
                            marker.display(),
                            namespace.display()
                        )
                        .into());
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    validate_repository_target(&namespace, &marker, &expected_owner)?;
                }
                Err(error) => {
                    return Err(format!(
                        "could not create repository engine namespace {}: {error}",
                        namespace.display()
                    )
                    .into());
                }
            }
        }
        Err(error) => {
            return Err(format!(
                "could not inspect repository engine namespace {}: {error}",
                namespace.display()
            )
            .into());
        }
    }

    validate_repository_target(&namespace, &marker, &expected_owner)?;
    let engine_target = engine_target.canonicalize()?;
    let namespace = namespace.canonicalize()?;
    if !namespace.starts_with(&engine_target) {
        return Err(format!(
            "repository engine namespace escaped the configured cache base (base {}, namespace {})",
            engine_target.display(),
            namespace.display()
        )
        .into());
    }
    Ok(namespace)
}

fn validate_repository_target(
    namespace: &Path,
    marker: &Path,
    expected_owner: &[u8],
) -> Result<()> {
    let namespace_metadata = fs::symlink_metadata(namespace)?;
    if !namespace_metadata.is_dir() || namespace_metadata.file_type().is_symlink() {
        return Err(format!(
            "refusing non-directory or symlink repository engine namespace {}",
            namespace.display()
        )
        .into());
    }
    let marker_metadata = fs::symlink_metadata(marker).map_err(|error| {
        format!(
            "could not inspect repository owner marker {}: {error}",
            marker.display()
        )
    })?;
    if !marker_metadata.is_file() || marker_metadata.file_type().is_symlink() {
        return Err(format!(
            "refusing non-file or symlink repository owner marker {}",
            marker.display()
        )
        .into());
    }
    let owner = fs::read(marker).map_err(|error| {
        format!(
            "could not read repository owner marker {}: {error}",
            marker.display()
        )
    })?;
    if owner != expected_owner {
        return Err(format!(
            "repository engine namespace owner mismatch or hash collision at {}",
            namespace.display()
        )
        .into());
    }
    Ok(())
}

fn artifact_from_line(line: &str) -> Option<PathBuf> {
    let message = serde_json::from_str::<CargoMessage>(line).ok()?;
    if message.reason.as_deref() != Some("compiler-artifact") {
        return None;
    }
    let target = message.target?;
    if target.name == "akibiyori" && target.kind.iter().any(|kind| kind == "bin") {
        message.executable
    } else {
        None
    }
}

fn open_existing_lock(path: &Path) -> Result<fs::File> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(format!(
            "refusing non-file or symlink engine lock {}",
            path.display()
        )
        .into());
    }
    Ok(OpenOptions::new().read(true).write(true).open(path)?)
}

pub(crate) fn spawn_cli(options: &Options, executable: &Path, output: &Path) -> Result<OwnedChild> {
    fs::create_dir_all(output)?;
    let mut command = Command::new(executable);
    command.current_dir(&options.repo);
    if let Some(manifest) = &options.manifest {
        command
            .arg("serve-showcase")
            .arg("--manifest")
            .arg(manifest);
        if !options.expected_sites.is_empty() {
            command
                .arg("--showcase-expected-sites")
                .arg(options.expected_sites.join(","));
        }
    } else {
        command
            .arg("serve")
            .arg("--config")
            .arg(options.config.as_ref().ok_or("missing validated config")?);
    }
    command
        .arg("--output")
        .arg(output)
        .arg("--host")
        .arg("127.0.0.1")
        .arg("--port")
        .arg("0")
        .arg("--base-path")
        .arg(&options.prefix);
    if !options.cobalt.is_empty() {
        command.arg("--cobalt").arg(&options.cobalt);
    }
    if !options.pagefind.is_empty() {
        command.arg("--pagefind").arg(&options.pagefind);
    }
    command.stdout(Stdio::piped()).stderr(Stdio::inherit());
    let child = spawn_group(command, OutputKind::Preview)?;
    Ok(child)
}

fn spawn_group(mut command: Command, kind: OutputKind) -> Result<OwnedChild> {
    let mut child = command.group_spawn()?;
    let Some(stdout) = child.inner().stdout.take() else {
        let (cleanup_confirmed, cleanup) = reap_after_setup_failure(&mut child);
        return Err(Box::new(SpawnFailure {
            message: format!("child stdout was not piped; {cleanup}"),
            cleanup_confirmed,
        }));
    };
    let pid = child.inner().id();
    let output = match OutputLines::from_stdout(stdout, kind) {
        Ok(output) => output,
        Err(error) => {
            let (cleanup_confirmed, cleanup) = reap_after_setup_failure(&mut child);
            return Err(Box::new(SpawnFailure {
                message: format!("could not start child stdout reader: {error}; {cleanup}"),
                cleanup_confirmed,
            }));
        }
    };
    Ok(OwnedChild {
        child,
        output,
        pid,
        status: None,
    })
}

fn reap_after_setup_failure(child: &mut GroupChild) -> (bool, String) {
    let kill = child.kill();
    match child.wait() {
        Ok(status) => (
            true,
            format!("setup-failed child reaped with {status} (kill: {kill:?})"),
        ),
        Err(wait_error) => (
            false,
            format!("child cleanup unconfirmed (kill: {kill:?}, wait: {wait_error})"),
        ),
    }
}
