use std::collections::VecDeque;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use akibiyori_preview_supervisor::{Options, RunEvent, run};

const OPERATION_SOURCE: &str = "Operations in the selected contracts.";
const OPERATION_MARKER: &str = "S04_SUPERVISOR_OPERATION";
const CSS_MARKER: &str = "S04_SUPERVISOR_CSS_FIRST";
const QUEUED_CSS_MARKER: &str = "S04_SUPERVISOR_CSS_QUEUED";
const FAILED_CSS_MARKER: &str = "S04_SUPERVISOR_CSS_PENDING_START";

#[test]
fn real_repository_changes_rebuild_keep_last_good_and_cleanup() {
    let source_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let source_root = source_root
        .canonicalize()
        .expect("canonical public repository");
    let workspace = tempfile::tempdir().expect("fresh copied-repository workspace");
    let workspace_root = workspace
        .path()
        .canonicalize()
        .expect("canonical fresh copied-repository workspace");
    let repository = workspace_root.join("akibiyori-copy");
    copy_public_tree(&source_root, &repository, Path::new(""))
        .expect("copy real public source while excluding generated/private paths");

    let supervisor_target = workspace_root.join("supervisor-state");
    let engine_base = std::env::var_os("DEV_ENGINE_TARGET")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/development/engine"));
    let engine_base = if engine_base.is_absolute() {
        engine_base
    } else {
        source_root.join(engine_base)
    };
    fs::create_dir_all(&engine_base).expect("create selected root engine cache base");
    let engine_base = engine_base
        .canonicalize()
        .expect("canonical selected root engine cache base");
    let engine_cache = tempfile::tempdir_in(&engine_base)
        .expect("fresh fixture-specific real engine cache beneath selected base");
    let engine_target = engine_cache
        .path()
        .canonicalize()
        .expect("canonical fixture-specific engine cache");
    let cargo = std::env::var_os("CARGO")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("cargo"));
    let cobalt = std::env::var("COBALT").unwrap_or_default();
    let pagefind = std::env::var("PAGEFIND").unwrap_or_default();
    let options = Options::new(
        repository.clone(),
        None,
        Some(PathBuf::from("akibiyori-docs.json")),
        String::new(),
        "127.0.0.1".to_owned(),
        0,
        Vec::new(),
        cobalt,
        pagefind,
        supervisor_target.clone(),
        engine_target,
        repository.clone(),
    )
    .expect("valid real-repository preview options")
    .with_cargo(cargo);

    let stop = Arc::new(AtomicBool::new(false));
    let signal_stop = Arc::clone(&stop);
    ctrlc::set_handler(move || signal_stop.store(true, Ordering::Release))
        .expect("install real termination forwarding for owned child cleanup");
    let (sender, receiver) = mpsc::channel();
    let run_stop = Arc::clone(&stop);
    let join = thread::spawn(move || {
        let result = run(options, run_stop, move |event| {
            let _ = sender.send(event);
        });
        if let Err(error) = &result {
            eprintln!("workflow supervisor returned error: {error}");
        }
        result
    });
    let mut running = Running {
        stop,
        join: Some(join),
    };
    let mut events = EventStream {
        receiver,
        backlog: VecDeque::new(),
        history: Vec::new(),
    };

    let ready = events.wait(Duration::from_secs(300), |event| {
        matches!(event, RunEvent::Ready { .. })
    });
    let RunEvent::Ready {
        url,
        pid: initial_pid,
        backend: initial_backend,
        executable: initial_executable,
    } = ready
    else {
        unreachable!("Ready predicate returns Ready")
    };
    events.clear_backlog();
    let front = front_address(&url).expect("stable front URL contains numeric host and port");
    let root = response_text(front, "/").expect("actual preview serves root over front listener");
    assert!(
        root.starts_with("HTTP/1.1 200"),
        "actual Docs root should return success"
    );
    let pagefind = response_text(front, "/pagefind/pagefind-ui.js")
        .expect("real Pagefind bundle is served through the front");
    assert!(
        pagefind.starts_with("HTTP/1.1 200"),
        "actual Pagefind bundle should return success"
    );

    let stylesheet = repository.join("theme/css/akibiyori.css");
    let original_css = fs::read(&stylesheet).expect("read copied source CSS before edits");
    let initial_css_response = response_bytes(front, "/css/akibiyori.css", "HTTP/1.0")
        .expect("read actual initial CSS response through the stable front");
    assert!(
        initial_css_response.starts_with(b"HTTP/1.0 200"),
        "actual initial CSS response should return success"
    );
    assert!(
        !response_has_header(&initial_css_response, b"Transfer-Encoding")
            .expect("inspect actual initial CSS response headers"),
        "HTTP/1.0 initial CSS response should have identity transfer framing"
    );
    let initial_css_body =
        response_body(&initial_css_response).expect("actual initial CSS response has a body");
    assert!(
        initial_css_body == original_css.as_slice(),
        "initial served CSS bytes differ from copied source before edits (served {} bytes, source {} bytes)",
        initial_css_body.len(),
        original_css.len()
    );

    let render_path = repository.join("src/render.rs");
    let original_render = fs::read_to_string(&render_path).expect("read copied Rust renderer");
    assert!(
        original_render.contains(OPERATION_SOURCE),
        "pinned operation-index literal exists"
    );
    let changed_render = original_render.replace(OPERATION_SOURCE, OPERATION_MARKER);
    assert_ne!(
        changed_render, original_render,
        "Rust source witness changed"
    );
    fs::write(&render_path, changed_render)
        .expect("write renderer marker only in copied repository");

    let mut css = fs::read_to_string(&stylesheet).expect("read copied embedded stylesheet");
    css.push_str(&format!("\n/* {CSS_MARKER} */\n"));
    fs::write(&stylesheet, css).expect("write first embedded CSS witness in copied repository");

    let cargo_started = events.wait(Duration::from_secs(30), |event| {
        matches!(event, RunEvent::CargoStarted { .. })
    });
    let RunEvent::CargoStarted {
        pid,
        at: started_at,
    } = cargo_started
    else {
        unreachable!()
    };
    let queued_edit_at = Instant::now();
    let mut css =
        fs::read_to_string(&stylesheet).expect("read copied stylesheet during real Cargo build");
    css.push_str(&format!("/* {QUEUED_CSS_MARKER} */\n"));
    fs::write(&stylesheet, css)
        .expect("queue a second real embedded-source save while Cargo is active");
    let finished = events.wait(Duration::from_secs(300), |event| matches!(event, RunEvent::CargoFinished { pid: finished_pid, .. } if *finished_pid == pid));
    let RunEvent::CargoFinished {
        success,
        at: finished_at,
        ..
    } = finished
    else {
        unreachable!()
    };
    assert!(
        success,
        "first Cargo build completes successfully despite the queued later save"
    );
    assert!(
        queued_edit_at < finished_at,
        "the second source save occurred before the observed Cargo build completed"
    );
    assert!(
        finished_at >= started_at,
        "Cargo finish follows its actual group spawn"
    );

    events.wait(Duration::from_secs(300), |event| {
        matches!(event, RunEvent::Rebuilt)
    });
    let first_rebuild_ready = events.wait(Duration::from_secs(120), |event| {
        matches!(event, RunEvent::Ready { .. })
    });
    let RunEvent::Ready {
        pid: first_rebuild_pid,
        backend: first_rebuild_backend,
        executable: first_rebuild_executable,
        ..
    } = first_rebuild_ready
    else {
        unreachable!()
    };
    assert_ne!(first_rebuild_pid, initial_pid);
    assert!(first_rebuild_executable.is_file());
    assert!(
        TcpStream::connect_timeout(&initial_backend, Duration::from_millis(200)).is_err(),
        "published replacement retires the actual old backend listener"
    );
    assert!(
        !initial_executable.exists(),
        "old immutable executable is removed after confirmed child cleanup"
    );
    let operation = wait_response_contains(
        front,
        "/reference/operations/",
        OPERATION_MARKER,
        Duration::from_secs(90),
    );
    assert!(
        operation.contains("HTTP/1.1 200"),
        "rebuilt real operation page is served"
    );
    let css_body = wait_response_contains(
        front,
        "/css/akibiyori.css",
        QUEUED_CSS_MARKER,
        Duration::from_secs(90),
    );
    assert!(
        css_body.contains(CSS_MARKER),
        "first embedded CSS save is present too"
    );

    let published_pid = events
        .latest_ready_pid()
        .expect("initial child is published");
    events.clear_backlog();
    let failed_render = format!(
        "{}\nthis is intentionally invalid Rust\n",
        fs::read_to_string(&render_path).unwrap()
    );
    fs::write(&render_path, failed_render).expect("make actual copied renderer fail compilation");
    events.wait(Duration::from_secs(300), |event| {
        matches!(event, RunEvent::BuildFailed { .. })
    });
    let still_served = response_text(front, "/reference/operations/")
        .expect("last good backend remains reachable after compile failure");
    assert!(still_served.contains(OPERATION_MARKER));
    assert_eq!(
        events.latest_ready_pid(),
        Some(published_pid),
        "compile failure does not replace the active CLI child"
    );

    events.clear_backlog();
    fs::write(&render_path, &original_render).expect("repair the real copied Rust source");
    events.wait(Duration::from_secs(30), |event| {
        matches!(event, RunEvent::CargoStarted { .. })
    });
    events.wait(Duration::from_secs(300), |event| {
        matches!(event, RunEvent::Rebuilt)
    });
    let replacement_ready = events.wait(Duration::from_secs(120), |event| {
        matches!(event, RunEvent::Ready { .. })
    });
    let RunEvent::Ready {
        pid: replacement_pid,
        ..
    } = replacement_ready
    else {
        unreachable!()
    };
    assert_ne!(
        replacement_pid, first_rebuild_pid,
        "new CLI is published after source repair"
    );
    assert!(
        TcpStream::connect_timeout(&first_rebuild_backend, Duration::from_millis(200)).is_err(),
        "source repair retires the previous backend listener"
    );
    assert!(!first_rebuild_executable.exists());
    let repaired = wait_response_contains(
        front,
        "/reference/operations/",
        OPERATION_SOURCE,
        Duration::from_secs(90),
    );
    assert!(
        !repaired.contains(OPERATION_MARKER),
        "source repair returns to original generated wording"
    );

    events.clear_backlog();
    let config_path = repository.join("akibiyori-docs.json");
    let original_config = fs::read(&config_path).expect("save copied input for repair");
    let old_pid = events.latest_ready_pid().expect("active CLI is published");
    fs::write(&config_path, b"{ this is not valid JSON\n")
        .expect("break the actual candidate config");
    let mut css =
        fs::read_to_string(&stylesheet).expect("read copied CSS before pending-start witness");
    css.push_str(&format!("/* {FAILED_CSS_MARKER} */\n"));
    fs::write(&stylesheet, css).expect("change embedded source with invalid candidate config");
    events.wait(Duration::from_secs(30), |event| {
        matches!(event, RunEvent::CargoStarted { .. })
    });
    events.wait(Duration::from_secs(300), |event| {
        matches!(event, RunEvent::StartFailed { .. })
    });
    let last_good = response_text(front, "/reference/operations/")
        .expect("candidate startup failure leaves previous CLI serving");
    assert!(last_good.contains(OPERATION_SOURCE));
    assert_eq!(
        events.latest_ready_pid(),
        Some(old_pid),
        "failed candidate is not published"
    );

    events.clear_backlog();
    let compiles_before_config_repair = events.cargo_started_count();
    fs::write(&config_path, original_config)
        .expect("repair actual config without changing Rust inputs");
    let repaired_ready = events.wait(Duration::from_secs(120), |event| {
        matches!(event, RunEvent::Ready { .. })
    });
    let RunEvent::Ready {
        pid: repaired_pid, ..
    } = repaired_ready
    else {
        unreachable!()
    };
    assert_ne!(
        repaired_pid, old_pid,
        "repaired authored config is published"
    );
    assert_eq!(
        events.cargo_started_count(),
        compiles_before_config_repair,
        "authored-input repair retries the retained executable without another Cargo build"
    );
    wait_response_contains(
        front,
        "/css/akibiyori.css",
        FAILED_CSS_MARKER,
        Duration::from_secs(90),
    );

    events.clear_backlog();
    let cargo_before_authored_edit = events.cargo_started_count();
    let stable_pid = events
        .latest_ready_pid()
        .expect("repaired CLI is published");
    let docs_path = repository.join("docs/docs.md");
    let mut docs = fs::read_to_string(&docs_path).expect("read copied authored Markdown");
    docs.push_str("\nS04_SUPERVISOR_AUTHORED_EDIT\n");
    fs::write(&docs_path, docs).expect("write a normal authored content change");
    events.wait(Duration::from_secs(30), |event| {
        matches!(event, RunEvent::Rebuilt)
    });
    let authored = wait_response_contains(
        front,
        "/docs/",
        "S04_SUPERVISOR_AUTHORED_EDIT",
        Duration::from_secs(90),
    );
    assert!(authored.contains("HTTP/1.1 200"));
    assert_eq!(events.cargo_started_count(), cargo_before_authored_edit);
    assert_eq!(events.latest_ready_pid(), Some(stable_pid));

    let sentinel_target = workspace_root.join("unowned-output");
    fs::create_dir_all(&sentinel_target).expect("sentinel root");
    let sentinel = sentinel_target.join("user-data.txt");
    fs::write(&sentinel, b"keep me\n").expect("write unknown output sentinel");
    let refusal = Options::new(
        repository.clone(),
        None,
        Some(PathBuf::from("akibiyori-docs.json")),
        String::new(),
        "127.0.0.1".to_owned(),
        0,
        Vec::new(),
        String::new(),
        String::new(),
        sentinel_target.clone(),
        workspace_root.join("other-engine"),
        repository.clone(),
    )
    .expect("valid options for ownership refusal");
    let refusal = run(refusal, Arc::new(AtomicBool::new(false)), |_| {});
    assert!(
        refusal.is_err(),
        "unknown nonempty supervisor target is refused before compilation"
    );
    assert_eq!(
        fs::read(&sentinel).expect("unknown sentinel remains"),
        b"keep me\n"
    );

    running
        .stop()
        .expect("normal cancellation reaps owned children and relay workers");
    assert!(
        TcpStream::connect_timeout(&front, Duration::from_millis(200)).is_err(),
        "front listener closes after cancellation"
    );
    let instances = supervisor_target.join("instances");
    assert!(
        fs::read_dir(instances)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(true),
        "confirmed owned preview slots are cleaned after child reaping"
    );
}

fn copy_public_tree(source: &Path, destination: &Path, _relative: &Path) -> std::io::Result<()> {
    let listing = Command::new("git")
        .arg("-C")
        .arg(source)
        .args(["ls-files", "-z"])
        .output()?;
    if !listing.status.success() {
        return Err(std::io::Error::other(format!(
            "git ls-files failed with {}",
            listing.status
        )));
    }
    let listing = String::from_utf8(listing.stdout)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    for entry in listing.split('\0').filter(|entry| !entry.is_empty()) {
        let relative = Path::new(entry);
        if relative == Path::new("tools/preview") || relative.starts_with("tools/preview") {
            continue;
        }
        let from = source.join(relative);
        let metadata = fs::symlink_metadata(&from)?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "tracked public source is not a regular file: {}",
                    from.display()
                ),
            ));
        }
        let to = destination.join(relative);
        let parent = to.parent().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "tracked path has no parent",
            )
        })?;
        fs::create_dir_all(parent)?;
        fs::copy(&from, &to)?;
    }
    Ok(())
}

fn front_address(url: &str) -> Result<SocketAddr, String> {
    let authority = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("unexpected Ready URL {url}"))?
        .split('/')
        .next()
        .unwrap_or_default();
    authority
        .parse()
        .map_err(|error| format!("invalid Ready authority {authority}: {error}"))
}

fn response_bytes(address: SocketAddr, path: &str, http_version: &str) -> std::io::Result<Vec<u8>> {
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(3))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    write!(
        stream,
        "GET {path} {http_version}\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response)?;
    Ok(response)
}

fn response_header_end(response: &[u8]) -> std::io::Result<usize> {
    response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "HTTP response has no header/body separator",
            )
        })
}

fn response_body(response: &[u8]) -> std::io::Result<&[u8]> {
    let separator = response_header_end(response)?;
    Ok(&response[separator + 4..])
}

fn response_has_header(response: &[u8], name: &[u8]) -> std::io::Result<bool> {
    let separator = response_header_end(response)?;
    Ok(response[..separator]
        .split(|byte| *byte == b'\n')
        .any(|line| {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            line.iter()
                .position(|byte| *byte == b':')
                .is_some_and(|colon| line[..colon].eq_ignore_ascii_case(name))
        }))
}

fn response_text(address: SocketAddr, path: &str) -> std::io::Result<String> {
    response_bytes(address, path, "HTTP/1.1")
        .map(|response| String::from_utf8_lossy(&response).into_owned())
}

fn wait_response_contains(
    address: SocketAddr,
    path: &str,
    expected: &str,
    timeout: Duration,
) -> String {
    let deadline = Instant::now() + timeout;
    let mut last = String::new();
    while Instant::now() < deadline {
        if let Ok(response) = response_text(address, path) {
            last = response;
            if last.contains(expected) {
                return last;
            }
        }
        thread::sleep(Duration::from_millis(500));
    }
    panic!(
        "timed out waiting for {expected:?} at {path}; last response began {:?}",
        last.get(..last.len().min(300)).unwrap_or(&last)
    );
}

struct EventStream {
    receiver: Receiver<RunEvent>,
    backlog: VecDeque<RunEvent>,
    history: Vec<RunEvent>,
}

impl EventStream {
    fn clear_backlog(&mut self) {
        self.backlog.clear();
    }

    fn wait<F>(&mut self, timeout: Duration, predicate: F) -> RunEvent
    where
        F: Fn(&RunEvent) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(index) = self.backlog.iter().position(&predicate) {
                return self
                    .backlog
                    .remove(index)
                    .expect("matched event index exists");
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for supervisor event"
            );
            let event = self
                .receiver
                .recv_timeout(remaining)
                .expect("supervisor event channel remains live");
            self.history.push(event.clone());
            if predicate(&event) {
                return event;
            }
            self.backlog.push_back(event);
        }
    }

    fn latest_ready_pid(&self) -> Option<u32> {
        self.history.iter().rev().find_map(|event| match event {
            RunEvent::Ready { pid, .. } => Some(*pid),
            _ => None,
        })
    }

    fn cargo_started_count(&self) -> usize {
        self.history
            .iter()
            .filter(|event| matches!(event, RunEvent::CargoStarted { .. }))
            .count()
    }
}

struct Running {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<Result<(), Box<dyn std::error::Error + Send + Sync>>>>,
}

impl Running {
    fn stop(&mut self) -> Result<(), String> {
        self.stop.store(true, Ordering::Release);
        let join = self
            .join
            .take()
            .ok_or_else(|| "supervisor thread already joined".to_owned())?;
        join.join()
            .map_err(|_| "supervisor thread panicked".to_owned())?
            .map_err(|error| error.to_string())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}
