#![cfg(feature = "live-preview")]

use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use akibiyori::{
    BuildOptions, PreviewControl, PreviewEvent, ServeOptions, ShowcaseBuildOptions, serve,
};
use notify::Watcher;
use tempfile::TempDir;

fn copy_tree(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).expect("create copied input directory");
    for entry in fs::read_dir(source).expect("read source fixture") {
        let entry = entry.expect("read fixture entry");
        let target = destination.join(entry.file_name());
        if entry.file_type().expect("fixture type").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).expect("copy fixture input");
        }
    }
}

fn find_file_with_extension(root: &Path, extension: &str) -> Option<std::path::PathBuf> {
    for entry in fs::read_dir(root).ok()? {
        let entry = entry.ok()?;
        let kind = entry.file_type().ok()?;
        if kind.is_dir() {
            if let Some(found) = find_file_with_extension(&entry.path(), extension) {
                return Some(found);
            }
        } else if kind.is_file()
            && entry
                .path()
                .extension()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.eq_ignore_ascii_case(extension))
        {
            return Some(entry.path());
        }
    }
    None
}

fn find_file_named_with_prefix(
    root: &Path,
    prefix: &str,
    extension: &str,
) -> Option<std::path::PathBuf> {
    for entry in fs::read_dir(root).ok()? {
        let entry = entry.ok()?;
        let kind = entry.file_type().ok()?;
        if kind.is_dir() {
            if let Some(found) = find_file_named_with_prefix(&entry.path(), prefix, extension) {
                return Some(found);
            }
        } else if kind.is_file()
            && entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(prefix) && name.ends_with(extension))
        {
            return Some(entry.path());
        }
    }
    None
}

fn find_file_containing(root: &Path, needle: &[u8]) -> Option<std::path::PathBuf> {
    for entry in fs::read_dir(root).ok()? {
        let entry = entry.ok()?;
        let kind = entry.file_type().ok()?;
        if kind.is_dir() {
            if let Some(found) = find_file_containing(&entry.path(), needle) {
                return Some(found);
            }
        } else if kind.is_file()
            && fs::read(entry.path())
                .is_ok_and(|bytes| bytes.windows(needle.len()).any(|window| window == needle))
        {
            return Some(entry.path());
        }
    }
    None
}

fn assert_mime(address: SocketAddr, path: &str, expected: &str) {
    let (headers, _) = request(address, path, "GET");
    assert!(headers.starts_with("HTTP/1.1 200"), "{path}: {headers}");
    assert!(
        headers.lines().any(
            |line| line.to_ascii_lowercase().starts_with("content-type:")
                && line.to_ascii_lowercase().contains(expected)
        ),
        "{path}: expected MIME {expected}; {headers}"
    );
}

fn request(address: SocketAddr, path: &str, method: &str) -> (String, Vec<u8>) {
    let mut stream = TcpStream::connect(address).expect("connect to real preview listener");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set read timeout");
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .expect("send HTTP request");
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 8192];
    let split = loop {
        let count = stream.read(&mut buffer).expect("read HTTP response");
        if count == 0 {
            break bytes
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .expect("response headers");
        }
        bytes.extend_from_slice(&buffer[..count]);
        if let Some(split) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            let header_text = String::from_utf8_lossy(&bytes[..split]);
            let content_length = header_text.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            });
            if method == "HEAD"
                || content_length.is_some_and(|expected| bytes.len() >= split + 4 + expected)
            {
                break split;
            }
        }
    };
    let header_text = String::from_utf8_lossy(&bytes[..split]).into_owned();
    let body = bytes[split + 4..].to_vec();
    let body = if header_text
        .lines()
        .any(|line| line.eq_ignore_ascii_case("transfer-encoding: chunked"))
    {
        decode_chunked_body(&body)
    } else {
        body
    };
    (header_text, body)
}

fn decode_chunked_body(raw: &[u8]) -> Vec<u8> {
    let mut decoded = Vec::new();
    let mut rest = raw;
    loop {
        let line_end = rest
            .windows(2)
            .position(|window| window == b"\r\n")
            .expect("chunk-size line");
        let size_text = std::str::from_utf8(&rest[..line_end]).expect("chunk-size ASCII");
        let size = usize::from_str_radix(size_text.split(';').next().expect("chunk size"), 16)
            .expect("valid chunk size");
        rest = &rest[line_end + 2..];
        if size == 0 {
            break;
        }
        assert!(rest.len() >= size + 2, "complete chunk data");
        decoded.extend_from_slice(&rest[..size]);
        assert_eq!(&rest[size..size + 2], b"\r\n", "chunk terminator");
        rest = &rest[size + 2..];
    }
    decoded
}

fn open_stalled_response(address: SocketAddr, path: &str) -> TcpStream {
    let mut stream = TcpStream::connect(address).expect("connect stalled preview peer");
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .expect("set stalled peer read timeout");
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .expect("send stalled peer request");
    let mut received = Vec::new();
    let mut buffer = [0_u8; 1024];
    while !received.windows(4).any(|window| window == b"\r\n\r\n") {
        let count = stream.read(&mut buffer).expect("read response headers");
        assert!(count > 0, "server closed before sending response headers");
        received.extend_from_slice(&buffer[..count]);
    }
    let headers = String::from_utf8_lossy(&received);
    assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
    stream
}

fn wait_event(receiver: &PreviewEvents, predicate: impl Fn(&PreviewEvent) -> bool) -> PreviewEvent {
    wait_event_with_timeout(receiver, Duration::from_secs(60), predicate)
}

fn wait_event_with_timeout(
    receiver: &PreviewEvents,
    timeout: Duration,
    predicate: impl Fn(&PreviewEvent) -> bool,
) -> PreviewEvent {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let event = receiver.recv_timeout(remaining).unwrap_or_else(|error| {
            panic!(
                "preview event before deadline ({error}); service result: {}",
                receiver.completion_description()
            )
        });
        if predicate(&event) {
            return event;
        }
    }
}

fn metadata_brief(path: &Path) -> String {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            let kind = if metadata.file_type().is_symlink() {
                "symlink"
            } else if metadata.is_file() {
                "file"
            } else if metadata.is_dir() {
                "directory"
            } else {
                "other"
            };
            format!("{kind}:{}", metadata.len())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "missing".into(),
        Err(error) => format!("unavailable:{}", error.kind()),
    }
}

/// Bounded output-path metadata for diagnosing an incomplete retry build.
/// This deliberately does not read or hash generated payload files.
fn preview_progress(output_root: &Path) -> String {
    let state = output_root.join(".akibiyori-preview-state");
    let generations = state.join("generations");
    let mut snapshot = format!(
        "heads={}; generations={}",
        metadata_brief(&state.join("heads.json")),
        metadata_brief(&generations)
    );
    let Ok(entries) = fs::read_dir(&generations) else {
        return snapshot;
    };
    for entry in entries.take(4).flatten() {
        let generation = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&generation) else {
            continue;
        };
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            continue;
        }
        let build = generation.join("build");
        let site = build.join("site");
        snapshot.push_str(&format!(
            "; generation={}:marker={},source={},site={},index.html={},pagefind={},large.bin={}",
            entry.file_name().to_string_lossy(),
            metadata_brief(&generation.join(".generation.json")),
            metadata_brief(&build.join("source")),
            metadata_brief(&site),
            metadata_brief(&site.join("index.html")),
            metadata_brief(&site.join("pagefind")),
            metadata_brief(&site.join("assets/large.bin")),
        ));
    }
    snapshot
}

struct PreviewEvents {
    receiver: mpsc::Receiver<PreviewEvent>,
    completion: Arc<Mutex<Option<Option<String>>>>,
}

impl PreviewEvents {
    fn recv_timeout(&self, timeout: Duration) -> Result<PreviewEvent, mpsc::RecvTimeoutError> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.receiver.try_recv() {
                Ok(event) => return Ok(event),
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(mpsc::RecvTimeoutError::Disconnected);
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
            if self.completion.lock().is_ok_and(|status| status.is_some()) {
                return Err(mpsc::RecvTimeoutError::Disconnected);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(mpsc::RecvTimeoutError::Timeout);
            }
            match self
                .receiver
                .recv_timeout(remaining.min(Duration::from_millis(50)))
            {
                Ok(event) => return Ok(event),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(error) => return Err(error),
            }
        }
    }

    fn completion_description(&self) -> String {
        match self.completion.lock() {
            Ok(status) => match status.as_ref() {
                Some(Some(error)) => format!("failed: {error}"),
                Some(None) => "completed successfully".into(),
                None => "still running".into(),
            },
            Err(_) => "completion status poisoned".into(),
        }
    }

    fn try_recv(&self) -> Result<PreviewEvent, mpsc::TryRecvError> {
        self.receiver.try_recv()
    }

    fn drain_queued(&self) -> Vec<PreviewEvent> {
        self.receiver.try_iter().collect()
    }
}

struct RunningPreview {
    control: PreviewControl,
    worker: Option<JoinHandle<Result<(), akibiyori::Error>>>,
}

impl RunningPreview {
    fn start(options: ServeOptions) -> (Self, PreviewEvents) {
        Self::start_with(options, |_| {})
    }

    fn start_with<F>(options: ServeOptions, mut on_event: F) -> (Self, PreviewEvents)
    where
        F: FnMut(PreviewEvent) + Send + 'static,
    {
        let control = PreviewControl::default();
        let worker_control = control.clone();
        let (event_tx, event_rx) = mpsc::channel();
        let completion = Arc::new(Mutex::new(None));
        let worker_completion = completion.clone();
        let worker = thread::spawn(move || {
            let result = serve(&options, &worker_control, |event| {
                on_event(event.clone());
                let _ = event_tx.send(event);
            });
            if let Ok(mut status) = worker_completion.lock() {
                *status = Some(result.as_ref().err().map(ToString::to_string));
            }
            result
        });
        (
            Self {
                control,
                worker: Some(worker),
            },
            PreviewEvents {
                receiver: event_rx,
                completion,
            },
        )
    }

    fn stop(mut self) -> Result<(), akibiyori::Error> {
        self.control.cancel();
        self.worker
            .take()
            .expect("preview worker is present")
            .join()
            .expect("preview worker did not panic")
    }
}

impl Drop for RunningPreview {
    fn drop(&mut self) {
        self.control.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct NoiseWriter {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl NoiseWriter {
    fn start(directory: std::path::PathBuf) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let worker = thread::spawn(move || {
            let path = directory.join("untracked-noise.tmp");
            let mut index = 0;
            while !worker_stop.load(Ordering::Acquire) {
                fs::write(&path, index.to_string()).expect("write untracked project noise");
                index += 1;
                thread::sleep(Duration::from_millis(10));
            }
            let _ = fs::remove_file(path);
        });
        Self {
            stop,
            worker: Some(worker),
        }
    }

    fn stop(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.join().expect("noise writer did not panic");
        }
    }
}

impl Drop for NoiseWriter {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[test]
#[ignore = "upstream watcher diagnostic; preview behavior is exercised through real service tests"]
fn recommended_watcher_observes_real_file_changes() {
    let temp = TempDir::new().expect("watch fixture");
    let (tx, rx) = mpsc::channel();
    let mut watcher = notify::RecommendedWatcher::new(
        move |event: notify::Result<notify::Event>| {
            let _ = tx.send(event);
        },
        notify::Config::default(),
    )
    .expect("create actual recommended watcher");
    watcher
        .watch(temp.path(), notify::RecursiveMode::NonRecursive)
        .expect("watch actual temp directory");
    thread::sleep(Duration::from_secs(2));
    let target = temp.path().join("input.md");
    fs::write(&target, "first").expect("create input");
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let event = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("actual watcher event")
            .expect("no watcher error");
        if event
            .paths
            .iter()
            .any(|path| path.file_name().is_some_and(|name| name == "input.md"))
        {
            break;
        }
    }
}

#[test]
fn real_server_serves_prefixed_site_and_recovers_after_invalid_edit() {
    let temp = TempDir::new().expect("preview fixture root");
    let project = temp.path().join("project");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
        &project,
    );
    let config = project.join("config.json");
    let page = project.join("content/index.md");
    let original = fs::read(&page).expect("read authored page");
    let mut build = BuildOptions::new(config, temp.path().join("preview"));
    build.base_path = "/docs".into();
    let options =
        ServeOptions::new(build).with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let (service, event_rx) = RunningPreview::start(options);

    let ready = match event_rx.recv_timeout(Duration::from_secs(60)) {
        Ok(event) => event,
        Err(error) => panic!(
            "preview did not reach Ready ({error}); service result: {:?}",
            service.stop()
        ),
    };
    assert!(matches!(ready, PreviewEvent::Ready { .. }), "{ready:?}");
    let (address, site_root, output_root) = match ready {
        PreviewEvent::Ready {
            address,
            url,
            site_root,
        } => {
            assert!(url.ends_with("/docs/"));
            let output_root = site_root
                .ancestors()
                .find(|path| {
                    path.file_name()
                        .is_some_and(|name| name == ".akibiyori-preview-state")
                })
                .and_then(Path::parent)
                .expect("preview output root")
                .to_path_buf();
            (address, site_root, output_root)
        }
        _ => unreachable!(),
    };
    let (root_headers, _) = request(address, "/?q=1", "GET");
    assert!(root_headers.starts_with("HTTP/1.1 308"));
    assert!(
        root_headers.contains("location: /docs/?q=1")
            || root_headers.contains("Location: /docs/?q=1")
    );
    let (headers, body) = request(address, "/docs/", "GET");
    assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("content-type: text/html")
    );
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("cache-control: no-store")
    );
    assert!(String::from_utf8_lossy(&body).contains("Observatory Catalog"));
    let (mount_headers, _) = request(address, "/docs?next=https://example.invalid/a//b", "GET");
    assert!(mount_headers.starts_with("HTTP/1.1 308"), "{mount_headers}");
    assert!(
        mount_headers.contains("location: /docs/?next=https://example.invalid/a//b")
            || mount_headers.contains("Location: /docs/?next=https://example.invalid/a//b"),
        "query bytes are preserved in the exact-prefix slash redirect: {mount_headers}"
    );
    let (head_headers, head_body) = request(address, "/docs/", "HEAD");
    assert!(head_headers.starts_with("HTTP/1.1 200"), "{head_headers}");
    assert!(head_body.is_empty(), "HEAD response contains no body");
    let (bad_headers, _) = request(address, "/docs/%2e%2e/config.json", "GET");
    assert!(bad_headers.starts_with("HTTP/1.1 400"), "{bad_headers}");
    let (bad_utf8_headers, _) = request(address, "/docs/%ff", "GET");
    assert!(
        bad_utf8_headers.starts_with("HTTP/1.1 400"),
        "{bad_utf8_headers}"
    );
    for path in ["/docs/%5c..%5cconfig.json", "/docs/%00", "/docs/%01"] {
        let (headers, _) = request(address, path, "GET");
        assert!(headers.starts_with("HTTP/1.1 400"), "{path}: {headers}");
    }
    for path in ["//reference", "/docs//reference", "/docs/%2freference"] {
        let (headers, _) = request(address, path, "GET");
        assert!(headers.starts_with("HTTP/1.1 400"), "{path}: {headers}");
    }
    for path in [
        "/docs/config.json",
        "/docs/content/index.md",
        "/docs/.akibiyori-preview-state/owner.json",
    ] {
        let (headers, _) = request(address, path, "GET");
        assert!(headers.starts_with("HTTP/1.1 404"), "{path}: {headers}");
    }
    let (listing_headers, _) = request(address, "/docs/pagefind/", "GET");
    assert!(
        listing_headers.starts_with("HTTP/1.1 404"),
        "directories without index files are not listed: {listing_headers}"
    );
    let (method_headers, _) = request(address, "/docs/", "POST");
    assert!(
        method_headers.starts_with("HTTP/1.1 405"),
        "{method_headers}"
    );
    let (redirect_headers, _) = request(address, "/docs/reference?q=1", "GET");
    assert!(
        redirect_headers.starts_with("HTTP/1.1 308"),
        "{redirect_headers}"
    );
    assert!(
        redirect_headers.contains("/docs/reference/?q=1"),
        "{redirect_headers}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let outside = temp.path().join("outside-secret.txt");
        fs::write(&outside, "secret").expect("write outside sentinel");
        symlink(&outside, site_root.join("leak")).expect("create escape symlink");
        let (escape_headers, _) = request(address, "/docs/leak", "GET");
        assert!(
            escape_headers.starts_with("HTTP/1.1 404"),
            "{escape_headers}"
        );

        let outside_site = temp.path().join("outside-site");
        fs::create_dir(&outside_site).expect("create outside site root");
        fs::write(outside_site.join("index.html"), b"outside site sentinel")
            .expect("write outside root sentinel");
        let held_site = site_root.with_extension("held");
        fs::rename(&site_root, &held_site).expect("hold actual generation root");
        symlink(&outside_site, &site_root).expect("replace site root with symlink");
        let (root_link_headers, root_link_body) = request(address, "/docs/", "GET");
        assert!(
            root_link_headers.starts_with("HTTP/1.1 404"),
            "{root_link_headers}"
        );
        assert_ne!(root_link_body, b"outside site sentinel");
        fs::remove_file(&site_root).expect("remove root symlink");
        fs::rename(&held_site, &site_root).expect("restore actual generation root");
        let (restored_headers, _) = request(address, "/docs/", "GET");
        assert!(
            restored_headers.starts_with("HTTP/1.1 200"),
            "{restored_headers}"
        );

        let served_parent = site_root.parent().expect("served root parent");
        let held_parent = served_parent.with_extension("held");
        let outside_parent = temp.path().join("outside-parent");
        fs::create_dir_all(outside_parent.join(site_root.file_name().expect("served root leaf")))
            .expect("create outside served root path");
        fs::write(
            outside_parent
                .join(site_root.file_name().expect("served root leaf"))
                .join("index.html"),
            b"outside parent sentinel",
        )
        .expect("write outside parent sentinel");
        fs::rename(served_parent, &held_parent).expect("hold actual served parent");
        symlink(&outside_parent, served_parent).expect("replace served parent with symlink");
        let (parent_headers, parent_body) = request(address, "/docs/", "GET");
        assert!(
            parent_headers.starts_with("HTTP/1.1 404"),
            "{parent_headers}"
        );
        assert_ne!(parent_body, b"outside parent sentinel");
        fs::remove_file(served_parent).expect("remove served parent symlink");
        fs::rename(&held_parent, served_parent).expect("restore served parent");
        let (parent_restored_headers, _) = request(address, "/docs/", "GET");
        assert!(
            parent_restored_headers.starts_with("HTTP/1.1 200"),
            "{parent_restored_headers}"
        );
        assert_eq!(
            fs::read(outside).expect("outside sentinel unchanged"),
            b"secret"
        );
    }

    fs::remove_file(&page).expect("remove authored page to produce a real build failure");
    let initial_failure = wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::BuildFailed { .. })
    });
    assert!(matches!(initial_failure, PreviewEvent::BuildFailed { .. }));
    assert!(
        !matches!(
            event_rx.recv_timeout(Duration::from_millis(1_200)),
            Ok(PreviewEvent::BuildFailed { .. })
        ),
        "an unchanged failed observation does not rebuild in a loop"
    );
    let (last_good_headers, last_good_body) = request(address, "/docs/", "GET");
    assert!(last_good_headers.starts_with("HTTP/1.1 200"));
    assert!(String::from_utf8_lossy(&last_good_body).contains("Observatory Catalog"));
    fs::write(&page, original).expect("restore authored page");
    wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });

    let config_path = project.join("config.json");
    for missing in ["missing-a.md", "missing-b.md"] {
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&config_path).expect("read config"))
                .expect("parse valid config");
        value["pages"][0]["source"] = serde_json::Value::String(format!("content/{missing}"));
        fs::write(
            &config_path,
            serde_json::to_vec_pretty(&value).expect("encode config"),
        )
        .expect("write changed config");
        let failure = wait_event(&event_rx, |event| {
            matches!(event, PreviewEvent::BuildFailed { .. })
        });
        assert!(matches!(failure, PreviewEvent::BuildFailed { .. }));
    }
    fs::write(project.join("content/missing-b.md"), "# Recovered page\n")
        .expect("create current missing dependency");
    wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    let mut value: serde_json::Value =
        serde_json::from_slice(&fs::read(&config_path).expect("read recovered config"))
            .expect("parse recovered config");
    value["pages"][0]["source"] =
        serde_json::Value::String("content/new-level-one/new-level-two/recovered.md".to_owned());
    fs::write(
        &config_path,
        serde_json::to_vec_pretty(&value).expect("encode nested missing config"),
    )
    .expect("select nested missing page");
    wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::BuildFailed { .. })
    });
    fs::create_dir(project.join("content/new-level-one")).expect("create first recovered parent");
    wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::BuildFailed { .. })
    });
    fs::create_dir(project.join("content/new-level-one/new-level-two"))
        .expect("create second recovered parent");
    wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::BuildFailed { .. })
    });
    fs::write(
        project.join("content/new-level-one/new-level-two/recovered.md"),
        "# Nested recovery\n",
    )
    .expect("create nested recovered page");
    wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    let (_, recovered_body) = request(address, "/docs/", "GET");
    assert!(String::from_utf8_lossy(&recovered_body).contains("Observatory Catalog"));
    let generation_dir = output_root.join(".akibiyori-preview-state/generations");
    let owned_generations = fs::read_dir(&generation_dir)
        .expect("read preview generations")
        .count();
    assert!(
        owned_generations <= 4,
        "retained generations remain bounded: {owned_generations}"
    );

    service.stop().expect("service stopped cleanly");
}

#[test]
fn real_showcase_preview_serves_nonfirst_docs_owner_under_global_prefix() {
    let temp = TempDir::new().expect("showcase preview fixture root");
    let demo_root = temp.path().join("demo");
    let docs_root = temp.path().join("docs");
    fs::create_dir_all(&demo_root).expect("create demo owner");
    fs::create_dir_all(&docs_root).expect("create Docs owner");
    fs::write(
        demo_root.join("index.md"),
        "# Demo API\n\nThe first owner.\n",
    )
    .expect("write demo home");
    fs::write(
        demo_root.join("reference.md"),
        "# Demo Reference\n\nThe API reference.\n",
    )
    .expect("write demo reference");
    fs::write(
        docs_root.join("manual.md"),
        "# Documentation Manual\n\nOriginal manual.\n",
    )
    .expect("write Docs page");
    fs::write(
        docs_root.join("reference.md"),
        "# Manual API Reference\n\nThe Docs owner reference.\n",
    )
    .expect("write Docs API reference");
    let contract = r#"{"openapi":"3.0.3","info":{"title":"Preview fixture API","version":"1.0.0"},"paths":{},"components":{"schemas":{}}}"#;
    fs::write(demo_root.join("contract.json"), contract).expect("write demo contract");
    fs::write(docs_root.join("contract.json"), contract).expect("write Docs contract");
    let demo_config = demo_root.join("config.json");
    let docs_config = docs_root.join("config.json");
    let demo_config_value = serde_json::json!({
        "version": 1,
        "title": "Demo API",
        "contracts": [
            {"id": "preview", "label": "Preview API", "path": "contract.json"}
        ],
        "pages": [
            {"source": "index.md", "title": "Demo API", "route": "/"},
            {"source": "reference.md", "title": "Demo Reference", "route": "/reference/"}
        ]
    });
    let docs_config_value = serde_json::json!({
        "version": 1,
        "title": "Documentation",
        "contracts": [
            {"id": "manual", "label": "Manual API", "path": "contract.json"}
        ],
        "pages": [
            {"source": "manual.md", "title": "Documentation Manual", "route": "/docs/"},
            {"source": "reference.md", "title": "Manual API Reference", "route": "/reference/"}
        ]
    });
    let write_demo_config = || {
        fs::write(
            &demo_config,
            serde_json::to_vec_pretty(&demo_config_value).expect("serialize demo config"),
        )
        .expect("write demo config");
    };
    write_demo_config();
    fs::write(
        &docs_config,
        serde_json::to_vec_pretty(&docs_config_value).expect("serialize Docs config"),
    )
    .expect("write Docs config");
    let manifest = temp.path().join("showcase.json");
    let manifest_value = serde_json::json!({
        "version": 1,
        "docs": {"site": "docs", "route": "/docs/", "label": "Manual"},
        "categories": [
            {"id": "demos", "label": "Demonstrations", "site": "demo", "route": "/"}
        ],
        "sites": [
            {
                "id": "demo",
                "label": "Demo API",
                "config": demo_config,
                "mount": "/api",
                "entry_route": "/reference/",
                "category": "demos"
            },
            {
                "id": "docs",
                "label": "Documentation",
                "config": docs_config,
                "mount": "/manual",
                "entry_route": "/docs/"
            }
        ]
    });
    fs::write(
        &manifest,
        serde_json::to_vec_pretty(&manifest_value).expect("serialize generic manifest"),
    )
    .expect("write generic manifest");
    let showcase = ShowcaseBuildOptions::new(&manifest, temp.path().join("preview"))
        .with_base_path("/preview");
    let options = ServeOptions::for_showcase(showcase)
        .with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let (service, events) = RunningPreview::start(options);
    let ready = match events.recv_timeout(Duration::from_secs(90)) {
        Ok(event) => event,
        Err(error) => panic!(
            "composed preview did not reach Ready ({error}); service result: {:?}",
            service.stop()
        ),
    };
    let (address, url) = match ready {
        PreviewEvent::Ready { address, url, .. } => (address, url),
        other => panic!("expected Ready, got {other:?}"),
    };
    assert!(url.ends_with("/preview/manual/docs/"), "{url}");
    let (manual_headers, manual_body) = request(address, "/preview/manual/docs/", "GET");
    assert!(
        manual_headers.starts_with("HTTP/1.1 200"),
        "{manual_headers}"
    );
    assert!(String::from_utf8_lossy(&manual_body).contains("Documentation Manual"));
    let (demo_headers, _) = request(address, "/preview/api/reference/", "GET");
    assert!(demo_headers.starts_with("HTTP/1.1 200"), "{demo_headers}");

    fs::write(
        demo_root.join("reference.md"),
        "# Demo Reference\n\nUpdated through the demo owner.\n",
    )
    .expect("edit non-Docs owner page");
    let updated = wait_event_with_timeout(&events, Duration::from_secs(30), |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    assert!(matches!(updated, PreviewEvent::Rebuilt { .. }));
    let (_, updated_body) = request(address, "/preview/api/reference/", "GET");
    assert!(String::from_utf8_lossy(&updated_body).contains("Updated through the demo owner"));

    let mut forbidden_manifest = manifest_value.clone();
    forbidden_manifest["sites"][0]["config"] =
        serde_json::json!(temp.path().join("preview/forbidden.json"));
    fs::write(
        &manifest,
        serde_json::to_vec_pretty(&forbidden_manifest).expect("serialize forbidden manifest"),
    )
    .expect("select a config under the managed preview output");
    wait_event_with_timeout(&events, Duration::from_secs(30), |event| {
        matches!(event, PreviewEvent::BuildFailed { .. })
    });
    let (last_good_headers, last_good_body) = request(address, "/preview/api/reference/", "GET");
    assert!(
        last_good_headers.starts_with("HTTP/1.1 200"),
        "{last_good_headers}"
    );
    assert!(String::from_utf8_lossy(&last_good_body).contains("Updated through the demo owner"));
    fs::write(
        &manifest,
        serde_json::to_vec_pretty(&manifest_value).expect("serialize restored manifest"),
    )
    .expect("restore valid showcase manifest");
    wait_event_with_timeout(&events, Duration::from_secs(30), |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    service.stop().expect("stop composed live preview");

    let mut docs_owned_by_demo = manifest_value;
    docs_owned_by_demo["docs"]["site"] = serde_json::json!("demo");
    docs_owned_by_demo["docs"]["route"] = serde_json::json!("/");
    docs_owned_by_demo["docs"]["label"] = serde_json::json!("Demo documentation");
    fs::write(
        &manifest,
        serde_json::to_vec_pretty(&docs_owned_by_demo).expect("serialize changed Docs ownership"),
    )
    .expect("change the Docs owner in the same manifest");
    let showcase = ShowcaseBuildOptions::new(&manifest, temp.path().join("preview"))
        .with_base_path("/preview");
    let options = ServeOptions::for_showcase(showcase)
        .without_watch()
        .with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let (reopened_service, reopened_events) = RunningPreview::start(options);
    let reopened = reopened_events
        .recv_timeout(Duration::from_secs(30))
        .expect("same manifest owner should reopen after Docs ownership changes");
    let (reopened_address, reopened_url) = match reopened {
        PreviewEvent::Ready { address, url, .. } => (address, url),
        other => panic!("expected Ready after Docs ownership change, got {other:?}"),
    };
    assert!(reopened_url.ends_with("/preview/api/"), "{reopened_url}");
    let (reopened_headers, _) = request(reopened_address, "/preview/api/", "GET");
    assert!(
        reopened_headers.starts_with("HTTP/1.1 200"),
        "{reopened_headers}"
    );
    reopened_service
        .stop()
        .expect("stop reopened composed live preview");
}

#[test]
fn real_theme_contract_atomic_config_and_asset_inputs_rebuild_over_http() {
    let temp = TempDir::new().expect("preview fixture root");
    let project = temp.path().join("project");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
        &project,
    );
    let theme_dir = project.join("themes/live-theme");
    fs::create_dir_all(&theme_dir).expect("create live theme input directory");
    fs::write(
        theme_dir.join("theme.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "version": 1,
            "id": "live-theme",
            "extends": "fumadocs",
            "stylesheet": "overrides.css",
            "assets": [{"source": "mark.txt", "target": "images/mark.txt"}],
            "font_faces": [{
                "id": "live-heading",
                "source": "heading.ttf",
                "weight": [400, 400],
                "style": "normal"
            }],
            "defaults": {"fonts": {
                "heading": {"face": "live-heading", "families": ["Arial"], "generic": "serif"}
            }},
            "variants": [
                {"id": "live-night", "label": "Live Night", "scheme": "dark", "colors": {}},
                {"id": "live-day", "label": "Live Day", "scheme": "light", "colors": {}}
            ]
        }))
        .expect("encode live theme manifest"),
    )
    .expect("write live theme manifest");
    fs::write(
        theme_dir.join("overrides.css"),
        "/* original theme css */\n",
    )
    .expect("write custom theme stylesheet");
    fs::write(theme_dir.join("mark.txt"), b"theme attachment").expect("write theme asset");
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("theme/profiles/pacific/fonts/red-hat-display.ttf"),
        theme_dir.join("heading.ttf"),
    )
    .expect("copy real bundled font into the theme fixture");
    let alternate_dir = project.join("themes/alternate-theme");
    fs::create_dir(&alternate_dir).expect("create second catalog theme directory");
    let alternate_manifest = alternate_dir.join("theme.json");
    fs::write(
        &alternate_manifest,
        serde_json::to_vec_pretty(&serde_json::json!({
            "version": 1,
            "id": "alternate-theme",
            "extends": "fumadocs",
            "variants": [
                {"id": "alternate-night", "label": "Alternate Night", "scheme": "dark", "colors": {}},
                {"id": "alternate-day", "label": "Alternate Day", "scheme": "light", "colors": {}}
            ]
        }))
        .expect("encode alternate theme manifest"),
    )
    .expect("write alternate theme manifest");
    let config = project.join("config.json");
    let mut config_value: serde_json::Value =
        serde_json::from_slice(&fs::read(&config).expect("read initial config"))
            .expect("parse initial config");
    config_value["theme"] = serde_json::json!({
        "catalog": [
            {"builtin": "fumadocs"},
            {"file": "themes/live-theme/theme.json"},
            {"file": "themes/alternate-theme/theme.json"}
        ],
        "deploy": {"dark": "live-night", "light": "live-day"}
    });
    let brand = project.join("content/brand.png");
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("examples/fumadocs-reference/assets/leaves-x64.png"),
        &brand,
    )
    .expect("copy real repository icon fixture");
    config_value["brand_icon"] = serde_json::Value::String("content/brand.png".to_owned());
    fs::write(
        &config,
        serde_json::to_vec_pretty(&config_value).expect("encode configured theme"),
    )
    .expect("select live theme and icon inputs");
    let assets = temp.path().join("author-assets");
    fs::create_dir(&assets).expect("create caller-cwd asset tree");
    fs::write(assets.join("attachment.csv"), "station,value\nA,17\n").expect("write caller asset");
    fs::write(
        assets.join("mark.svg"),
        b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 1 1\"><path d=\"M0 0h1v1H0z\"/></svg>",
    )
    .expect("write caller SVG asset");
    fs::create_dir(assets.join("nested")).expect("create nested asset directory");
    fs::write(assets.join("nested/data.csv"), "station,value\nB,23\n").expect("write nested asset");

    let mut build = BuildOptions::new(&config, temp.path().join("preview"));
    build.base_path = "/docs".into();
    let options = ServeOptions::new(build)
        .with_assets(assets.clone())
        .with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let (service, event_rx) = RunningPreview::start(options);
    let ready = match event_rx.recv_timeout(Duration::from_secs(60)) {
        Ok(event) => event,
        Err(error) => panic!(
            "preview did not reach Ready ({error}); service result: {:?}",
            service.stop()
        ),
    };
    let (address, mut site_root) = match ready {
        PreviewEvent::Ready {
            address, site_root, ..
        } => (address, site_root),
        other => panic!("expected Ready, got {other:?}"),
    };

    assert_mime(address, "/docs/themes/live-theme/styles.css", "text/css");
    assert_mime(
        address,
        "/docs/themes/live-theme/images/mark.txt",
        "text/plain",
    );
    assert_mime(address, "/docs/assets/mark.svg", "image/svg+xml");
    assert_mime(
        address,
        "/docs/themes/live-theme/fonts/live-heading-normal-400-400.ttf",
        "font/ttf",
    );
    assert_mime(address, "/docs/icons/brand.png", "image/png");
    assert_mime(address, "/docs/assets/attachment.csv", "text/csv");
    assert_mime(address, "/docs/assets/nested/data.csv", "text/csv");
    let javascript = find_file_with_extension(&site_root, "js").expect("Pagefind JS bundle");
    let javascript_path = javascript.strip_prefix(&site_root).expect("JS site path");
    assert_mime(
        address,
        &format!("/docs/{}", javascript_path.to_string_lossy()),
        "javascript",
    );
    let pagefind_wasm = find_file_named_with_prefix(&site_root, "wasm.", ".pagefind")
        .expect("real Pagefind wasm.*.pagefind bundle");
    let wasm_bytes = fs::read(&pagefind_wasm).expect("read actual Pagefind compressed WASM");
    let wasm_path = pagefind_wasm
        .strip_prefix(&site_root)
        .expect("Pagefind WASM site path");
    let (wasm_headers, served_wasm) = request(
        address,
        &format!("/docs/{}", wasm_path.to_string_lossy()),
        "GET",
    );
    assert!(wasm_headers.starts_with("HTTP/1.1 200"), "{wasm_headers}");
    assert_eq!(
        served_wasm, wasm_bytes,
        "Pagefind binary bytes are unchanged"
    );
    assert!(
        wasm_headers
            .lines()
            .all(|line| !line.to_ascii_lowercase().starts_with("content-encoding:")),
        "the .pagefind payload has no incorrect gzip Content-Encoding: {wasm_headers}"
    );
    assert!(
        wasm_headers
            .to_ascii_lowercase()
            .contains("content-type: application/octet-stream"),
        "binary Pagefind payload has safe generic MIME: {wasm_headers}"
    );
    fs::write(
        theme_dir.join("overrides.css"),
        "/* updated live theme stylesheet */\n",
    )
    .expect("edit declared stylesheet after Ready");
    let rebuilt = wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    if let PreviewEvent::Rebuilt { site_root: current } = rebuilt {
        site_root = current;
    }
    let (_, css) = request(address, "/docs/themes/live-theme/styles.css", "GET");
    assert!(String::from_utf8_lossy(&css).contains("updated live theme stylesheet"));

    let mut alternate_value: serde_json::Value =
        serde_json::from_slice(&fs::read(&alternate_manifest).expect("read alternate theme"))
            .expect("parse alternate theme");
    alternate_value["variants"][0]["label"] =
        serde_json::Value::String("Alternate Night Edited".into());
    fs::write(
        &alternate_manifest,
        serde_json::to_vec_pretty(&alternate_value).expect("encode changed alternate theme"),
    )
    .expect("edit second catalog manifest after Ready");
    let rebuilt = wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    if let PreviewEvent::Rebuilt { site_root: current } = rebuilt {
        site_root = current;
    }

    let contract = project.join("contracts/catalog.json");
    let mut contract_value: serde_json::Value =
        serde_json::from_slice(&fs::read(&contract).expect("read contract"))
            .expect("parse contract");
    contract_value["paths"]["/observations/{observation_id}"]["get"]["summary"] =
        serde_json::Value::String("Changed Observation Summary".into());
    fs::write(
        &contract,
        serde_json::to_vec_pretty(&contract_value).expect("encode changed contract"),
    )
    .expect("edit contract after Ready");
    let rebuilt = wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    if let PreviewEvent::Rebuilt { site_root: current } = rebuilt {
        site_root = current;
    }
    let contract_page = find_file_containing(&site_root, b"Changed Observation Summary")
        .expect("generated operation page contains updated OpenAPI summary");
    let contract_path = contract_page
        .strip_prefix(&site_root)
        .expect("contract page site path");
    let (_, reference) = request(
        address,
        &format!("/docs/{}", contract_path.to_string_lossy()),
        "GET",
    );
    assert!(String::from_utf8_lossy(&reference).contains("Changed Observation Summary"));

    let original_config = fs::read(&config).expect("read config before atomic replacement");
    let mut atomic_config: serde_json::Value =
        serde_json::from_slice(&original_config).expect("parse config before atomic replacement");
    atomic_config["title"] = serde_json::Value::String("Atomic Config Replacement".into());
    let replacement = config.with_extension("json.next");
    fs::write(
        &replacement,
        serde_json::to_vec_pretty(&atomic_config).expect("encode atomic replacement"),
    )
    .expect("write replacement config sibling");
    fs::rename(&replacement, &config).expect("atomically replace config file");
    wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    let (_, home) = request(address, "/docs/", "GET");
    assert!(String::from_utf8_lossy(&home).contains("Atomic Config Replacement"));

    fs::remove_dir_all(assets.join("nested")).expect("remove nested selected asset directory");
    wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    let (removed_headers, _) = request(address, "/docs/assets/nested/data.csv", "GET");
    assert!(
        removed_headers.starts_with("HTTP/1.1 404"),
        "{removed_headers}"
    );
    fs::create_dir(assets.join("nested")).expect("recreate nested selected asset directory");
    fs::write(assets.join("nested/data.csv"), "station,value\nB,24\n")
        .expect("restore nested asset with new bytes");
    wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    let (_, recovered_asset) = request(address, "/docs/assets/nested/data.csv", "GET");
    assert_eq!(recovered_asset, b"station,value\nB,24\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let outside_asset = temp.path().join("outside-asset.csv");
        fs::write(&outside_asset, "secret,not-copied\n").expect("write outside asset sentinel");
        let invalid_link = assets.join("nested/escape.csv");
        symlink(&outside_asset, &invalid_link).expect("insert forbidden asset symlink");
        let link_failure = wait_event(&event_rx, |event| {
            matches!(event, PreviewEvent::BuildFailed { .. })
        });
        assert!(matches!(link_failure, PreviewEvent::BuildFailed { .. }));
        let (link_headers, _) = request(address, "/docs/assets/nested/escape.csv", "GET");
        assert!(link_headers.starts_with("HTTP/1.1 404"), "{link_headers}");
        assert_eq!(
            fs::read(&outside_asset).expect("outside asset sentinel remains unchanged"),
            b"secret,not-copied\n"
        );
        fs::remove_file(invalid_link).expect("remove forbidden asset symlink");
        wait_event(&event_rx, |event| {
            matches!(event, PreviewEvent::Rebuilt { .. })
        });
    }

    let old_font = fs::read(theme_dir.join("heading.ttf")).expect("read live font");
    fs::remove_file(theme_dir.join("heading.ttf")).expect("remove declared font input");
    let font_failure = wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::BuildFailed { .. })
    });
    assert!(matches!(font_failure, PreviewEvent::BuildFailed { .. }));
    assert_mime(
        address,
        "/docs/themes/live-theme/fonts/live-heading-normal-400-400.ttf",
        "font/ttf",
    );
    fs::write(theme_dir.join("heading.ttf"), old_font).expect("restore declared font input");
    wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    let old_icon = fs::read(&brand).expect("read authored brand icon");
    fs::remove_file(&brand).expect("remove declared brand icon input");
    let icon_failure = wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::BuildFailed { .. })
    });
    assert!(matches!(icon_failure, PreviewEvent::BuildFailed { .. }));
    assert_mime(address, "/docs/icons/brand.png", "image/png");
    fs::write(&brand, old_icon).expect("restore declared brand icon");
    wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    service.stop().expect("service stopped cleanly");
}

#[cfg(unix)]
#[test]
fn real_service_rebuilds_css_changed_through_authorized_theme_root_alias() {
    use std::os::unix::fs::symlink;

    let temp = TempDir::new().expect("preview fixture root");
    let project = temp.path().join("P");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
        &project,
    );
    let stylesheet = project.join("themes/neutral-example/overrides.css");
    let initial_css = fs::read(&stylesheet).expect("read public theme stylesheet");
    let updated_css = b"/* edited through unchanged config-root alias */\n";
    let config = project.join("config-theme.json");
    let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);

    // Real-root control uses the same public theme and output-independent
    // content before the aliased-root observation begins.
    let control = ServeOptions::new(BuildOptions::new(
        &config,
        temp.path().join("preview-real-root"),
    ))
    .with_address(address);
    let control_output = temp.path().join("preview-real-root");
    let (control_service, control_events) = RunningPreview::start(control);
    let control_ready = match control_events.recv_timeout(Duration::from_secs(90)) {
        Ok(event) => event,
        Err(error) => {
            let completion_before_cancel = control_events.completion_description();
            let progress_before_cancel = preview_progress(&control_output);
            let stop_after_cancel = control_service.stop();
            panic!(
                "real-root control did not reach Ready ({error}); completion before cancel: {completion_before_cancel}; output progress before cancel: {progress_before_cancel}; stop result after cancellation/join: {stop_after_cancel:?}"
            );
        }
    };
    let control_address = match control_ready {
        PreviewEvent::Ready { address, .. } => address,
        other => panic!("expected real-root Ready, got {other:?}"),
    };
    let (control_headers, control_css) =
        request(control_address, "/themes/neutral-example/styles.css", "GET");
    assert!(
        control_headers.starts_with("HTTP/1.1 200"),
        "{control_headers}"
    );
    assert_eq!(control_css, initial_css);
    fs::write(&stylesheet, updated_css).expect("edit real-root control stylesheet");
    wait_event(&control_events, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    let (control_updated_headers, control_updated_css) =
        request(control_address, "/themes/neutral-example/styles.css", "GET");
    assert!(
        control_updated_headers.starts_with("HTTP/1.1 200"),
        "{control_updated_headers}"
    );
    assert_eq!(control_updated_css, updated_css);
    control_service
        .stop()
        .expect("real-root control stopped cleanly");
    fs::write(&stylesheet, &initial_css).expect("restore original before alias control");

    let current = temp.path().join("CURRENT");
    symlink(&project, &current).expect("create authorized current-root alias");
    let current_target = fs::read_link(&current).expect("record unchanged alias target");
    let alias_output = temp.path().join("preview-current-root");
    let options = ServeOptions::new(BuildOptions::new(
        current.join("config-theme.json"),
        alias_output.clone(),
    ))
    .with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let (service, events) = RunningPreview::start(options);
    let ready = match events.recv_timeout(Duration::from_secs(90)) {
        Ok(event) => event,
        Err(error) => {
            let completion_before_cancel = events.completion_description();
            let progress_before_cancel = preview_progress(&alias_output);
            let stop_after_cancel = service.stop();
            panic!(
                "aliased-root preview did not reach Ready ({error}); completion before cancel: {completion_before_cancel}; output progress before cancel: {progress_before_cancel}; stop result after cancellation/join: {stop_after_cancel:?}"
            );
        }
    };
    let address = match ready {
        PreviewEvent::Ready { address, .. } => address,
        other => panic!("expected Ready, got {other:?}"),
    };
    let (initial_headers, served_initial) =
        request(address, "/themes/neutral-example/styles.css", "GET");
    assert!(
        initial_headers.starts_with("HTTP/1.1 200"),
        "{initial_headers}"
    );
    assert_eq!(served_initial, initial_css);

    fs::write(&stylesheet, updated_css).expect("edit only the physical stylesheet");
    assert_eq!(
        fs::read_link(&current).expect("read alias after stylesheet edit"),
        current_target,
        "the directory alias stays unchanged while its outside child changes"
    );
    wait_event(&events, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    let (updated_headers, served_updated) =
        request(address, "/themes/neutral-example/styles.css", "GET");
    assert!(
        updated_headers.starts_with("HTTP/1.1 200"),
        "{updated_headers}"
    );
    assert_eq!(served_updated, updated_css);
    service.stop().expect("preview stopped cleanly");
}

#[cfg(unix)]
#[test]
fn cli_rejects_fifo_config_and_showcase_inputs_without_blocking() {
    use std::process::{Command, Stdio};

    fn create_fifo(path: &Path) {
        let status = Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("run the host mkfifo utility");
        assert!(status.success(), "mkfifo creates an actual FIFO");
    }

    fn finish_promptly(mut child: std::process::Child, label: &str) -> std::process::Output {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if child.try_wait().expect("poll real CLI child").is_some() {
                return child.wait_with_output().expect("collect CLI output");
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{label} CLI remained blocked on a FIFO input");
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    let temp = TempDir::new().expect("FIFO CLI fixture");
    let project = temp.path().join("project");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
        &project,
    );
    let fifo_config = project.join("fifo-config.json");
    create_fifo(&fifo_config);
    let output = Command::new(env!("CARGO_BIN_EXE_akibiyori"))
        .args(["build", "--config"])
        .arg(&fifo_config)
        .args(["--output"])
        .arg(temp.path().join("fifo-config-output"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start actual CLI with FIFO config");
    let output = finish_promptly(output, "config");
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("regular file"),
        "config FIFO is rejected before open: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let fifo_showcase = temp.path().join("fifo-showcase.json");
    create_fifo(&fifo_showcase);
    let output = Command::new(env!("CARGO_BIN_EXE_akibiyori"))
        .args(["build", "--config"])
        .arg(project.join("config.json"))
        .args(["--output"])
        .arg(temp.path().join("fifo-showcase-output"))
        .args(["--showcase-manifest"])
        .arg(&fifo_showcase)
        .args(["--showcase-site", "demo"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start actual CLI with FIFO showcase manifest");
    let output = finish_promptly(output, "showcase manifest");
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("regular file"),
        "showcase FIFO is rejected before open: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn owned_cli_primary_config_fifo_is_rejected_then_regular_repair_rebuilds() {
    use std::os::unix::fs::FileTypeExt;
    use std::process::{Child, Command, ExitStatus, Stdio};

    struct OwnedCli {
        child: Option<Child>,
        config: std::path::PathBuf,
        backup: std::path::PathBuf,
        page: std::path::PathBuf,
        page_backup: std::path::PathBuf,
    }

    enum InterruptOutcome {
        AlreadyExited(ExitStatus),
        Interrupted(ExitStatus),
    }

    impl OwnedCli {
        fn child_mut(&mut self) -> &mut Child {
            self.child.as_mut().expect("owned CLI child is present")
        }

        fn interrupt_and_wait(&mut self) -> ExitStatus {
            match interrupt_child_and_wait(self.child_mut(), Duration::from_secs(10))
                .expect("owned CLI exits after SIGINT within the bound")
            {
                InterruptOutcome::AlreadyExited(status) => {
                    panic!("owned CLI exited before targeted Ctrl-C: {status}")
                }
                InterruptOutcome::Interrupted(status) => status,
            }
        }
    }

    impl Drop for OwnedCli {
        fn drop(&mut self) {
            if let Some(mut child) = self.child.take()
                && interrupt_child_and_wait(&mut child, Duration::from_secs(2)).is_err()
            {
                let _ = child.kill();
                let _ = child.wait();
            }
            if fs::symlink_metadata(&self.config)
                .is_ok_and(|metadata| metadata.file_type().is_fifo())
                && self.backup.is_file()
            {
                let _ = fs::remove_file(&self.config);
                let _ = fs::rename(&self.backup, &self.config);
            }
            if fs::symlink_metadata(&self.page).is_ok_and(|metadata| metadata.file_type().is_fifo())
                && self.page_backup.is_file()
            {
                let _ = fs::remove_file(&self.page);
                let _ = fs::rename(&self.page_backup, &self.page);
            }
        }
    }

    fn interrupt_child_and_wait(
        child: &mut Child,
        timeout: Duration,
    ) -> Result<InterruptOutcome, ()> {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(InterruptOutcome::AlreadyExited(status)),
            Ok(None) => {}
            Err(_) => return Err(()),
        }
        let signal = Command::new("/bin/kill")
            .args(["-INT", &child.id().to_string()])
            .status()
            .map_err(|_| ())?;
        if !signal.success() {
            return Err(());
        }
        wait_child(child, timeout).map(InterruptOutcome::Interrupted)
    }

    fn wait_child(child: &mut Child, timeout: Duration) -> Result<ExitStatus, ()> {
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Ok(status),
                Ok(None) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(20));
                }
                _ => return Err(()),
            }
        }
    }

    fn wait_log_contains(
        child: &mut Child,
        stdout: &Path,
        stderr: &Path,
        needle: &str,
        timeout: Duration,
    ) -> (String, String) {
        let deadline = Instant::now() + timeout;
        loop {
            let out = fs::read_to_string(stdout).unwrap_or_default();
            let err = fs::read_to_string(stderr).unwrap_or_default();
            if out.contains(needle) || err.contains(needle) {
                return (out, err);
            }
            if let Ok(Some(status)) = child.try_wait() {
                panic!("owned CLI exited {status} before `{needle}`; stdout={out}; stderr={err}");
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for `{needle}`; stdout={out}; stderr={err}"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn log_offsets(stdout: &Path, stderr: &Path) -> (u64, u64) {
        (
            fs::metadata(stdout).map_or(0, |metadata| metadata.len()),
            fs::metadata(stderr).map_or(0, |metadata| metadata.len()),
        )
    }

    fn wait_log_contains_since(
        child: &mut Child,
        stdout: &Path,
        stderr: &Path,
        offsets: (u64, u64),
        needle: &str,
        timeout: Duration,
    ) -> (String, String) {
        let deadline = Instant::now() + timeout;
        loop {
            let stdout_bytes = fs::read(stdout).unwrap_or_default();
            let stderr_bytes = fs::read(stderr).unwrap_or_default();
            let out =
                String::from_utf8_lossy(stdout_bytes.get(offsets.0 as usize..).unwrap_or_default())
                    .into_owned();
            let err =
                String::from_utf8_lossy(stderr_bytes.get(offsets.1 as usize..).unwrap_or_default())
                    .into_owned();
            if out.contains(needle) || err.contains(needle) {
                return (out, err);
            }
            if let Ok(Some(status)) = child.try_wait() {
                panic!("owned CLI exited {status} before `{needle}`; stdout={out}; stderr={err}");
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for `{needle}` after phase boundary; stdout={out}; stderr={err}"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn make_fifo(path: &Path) {
        let status = Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("create actual host FIFO");
        assert!(status.success(), "host mkfifo succeeds");
    }

    let temp = TempDir::new().expect("owned CLI FIFO fixture");
    let project = temp.path().join("project");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
        &project,
    );
    let config = project.join("config.json");
    let page = project.join("content/index.md");
    let backup = project.join("config.saved.json");
    let page_backup = project.join("index.saved.md");
    let fifo_staging = project.join("config.fifo");
    let repair_staging = project.join("config.repair.json");
    let output = temp.path().join("preview");
    let stdout_path = temp.path().join("cli.stdout.log");
    let stderr_path = temp.path().join("cli.stderr.log");
    let probe = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .expect("reserve a known loopback port");
    let address = probe.local_addr().unwrap();
    drop(probe);

    let child = Command::new(env!("CARGO_BIN_EXE_akibiyori"))
        .args(["serve", "--config"])
        .arg(&config)
        .args(["--output"])
        .arg(&output)
        .args(["--host", "127.0.0.1", "--port"])
        .arg(address.port().to_string())
        .stdout(Stdio::from(fs::File::create(&stdout_path).unwrap()))
        .stderr(Stdio::from(fs::File::create(&stderr_path).unwrap()))
        .spawn()
        .expect("start actual compiled Akibiyori CLI");
    let mut cli = OwnedCli {
        child: Some(child),
        config: config.clone(),
        backup: backup.clone(),
        page: page.clone(),
        page_backup: page_backup.clone(),
    };
    let (ready_stdout, ready_stderr) = wait_log_contains(
        cli.child_mut(),
        &stdout_path,
        &stderr_path,
        "preview ready:",
        Duration::from_secs(60),
    );
    assert!(ready_stdout.contains(&format!("127.0.0.1:{}", address.port())));
    assert!(!ready_stderr.contains("error:"), "{ready_stderr}");
    let (last_good_headers, last_good_body) = request(address, "/", "GET");
    assert!(
        last_good_headers.starts_with("HTTP/1.1 200"),
        "{last_good_headers}"
    );
    assert!(String::from_utf8_lossy(&last_good_body).contains("Observatory Catalog"));

    fs::copy(&config, &backup).expect("retain a regular repair copy");
    make_fifo(&fifo_staging);
    let config_fifo_boundary = log_offsets(&stdout_path, &stderr_path);
    fs::rename(&fifo_staging, &config).expect("atomically replace primary config with FIFO");
    let (_, failure_stderr) = wait_log_contains_since(
        cli.child_mut(),
        &stdout_path,
        &stderr_path,
        config_fifo_boundary,
        "regular file",
        Duration::from_secs(30),
    );
    assert!(failure_stderr.contains("regular file"), "{failure_stderr}");
    let fifo_metadata = fs::symlink_metadata(&config).expect("inspect installed config FIFO");
    assert!(fifo_metadata.file_type().is_fifo());
    let (still_served_headers, still_served_body) = request(address, "/", "GET");
    assert!(
        still_served_headers.starts_with("HTTP/1.1 200"),
        "{still_served_headers}"
    );
    assert!(String::from_utf8_lossy(&still_served_body).contains("Observatory Catalog"));

    fs::copy(&backup, &repair_staging).expect("prepare regular config repair");
    let config_repair_boundary = log_offsets(&stdout_path, &stderr_path);
    fs::rename(&repair_staging, &config).expect("atomically restore regular primary config");
    let (repaired_stdout, _) = wait_log_contains_since(
        cli.child_mut(),
        &stdout_path,
        &stderr_path,
        config_repair_boundary,
        "preview rebuilt:",
        Duration::from_secs(60),
    );
    assert!(repaired_stdout.contains("preview rebuilt:"));

    fs::copy(&page, &page_backup).expect("retain regular Markdown repair copy");
    let body_fifo_staging = project.join("index.fifo");
    make_fifo(&body_fifo_staging);
    let body_fifo_boundary = log_offsets(&stdout_path, &stderr_path);
    fs::rename(&body_fifo_staging, &page).expect("atomically replace Markdown with host FIFO");
    let (_, body_failure_stderr) = wait_log_contains_since(
        cli.child_mut(),
        &stdout_path,
        &stderr_path,
        body_fifo_boundary,
        "regular file",
        Duration::from_secs(30),
    );
    assert!(
        body_failure_stderr.contains("regular file"),
        "{body_failure_stderr}"
    );
    assert!(fs::symlink_metadata(&page).unwrap().file_type().is_fifo());
    let (body_last_good_headers, body_last_good) = request(address, "/", "GET");
    assert!(
        body_last_good_headers.starts_with("HTTP/1.1 200"),
        "{body_last_good_headers}"
    );
    assert!(String::from_utf8_lossy(&body_last_good).contains("Observatory Catalog"));

    let body_repair_staging = project.join("index.repair.md");
    fs::write(
        &body_repair_staging,
        "# Repaired from FIFO\n\nRegular Markdown is restored.\n",
    )
    .expect("write regular Markdown repair");
    let body_repair_boundary = log_offsets(&stdout_path, &stderr_path);
    fs::rename(&body_repair_staging, &page).expect("atomically restore regular Markdown");
    let (body_repaired_stdout, _) = wait_log_contains_since(
        cli.child_mut(),
        &stdout_path,
        &stderr_path,
        body_repair_boundary,
        "preview rebuilt:",
        Duration::from_secs(60),
    );
    assert!(body_repaired_stdout.contains("preview rebuilt:"));
    let (body_repaired_headers, body_repaired) = request(address, "/", "GET");
    assert!(
        body_repaired_headers.starts_with("HTTP/1.1 200"),
        "{body_repaired_headers}"
    );
    assert!(String::from_utf8_lossy(&body_repaired).contains("Regular Markdown is restored"));

    let status = cli.interrupt_and_wait();
    assert!(
        status.success(),
        "owned CLI exits 0 after targeted Ctrl-C: {status}"
    );
    cli.child.take();

    let invalid_project = temp.path().join("invalid-project");
    fs::create_dir_all(&invalid_project).expect("create invalid-input CLI fixture");
    let invalid_config = invalid_project.join("config.json");
    fs::write(&invalid_config, b"{").expect("write malformed config input");
    let invalid_child = Command::new(env!("CARGO_BIN_EXE_akibiyori"))
        .args(["build", "--config"])
        .arg(&invalid_config)
        .args(["--output"])
        .arg(temp.path().join("invalid-output"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start actual CLI with malformed config");
    let mut invalid_cli = OwnedCli {
        child: Some(invalid_child),
        config: invalid_config,
        backup: invalid_project.join("config.backup.json"),
        page: invalid_project.join("index.md"),
        page_backup: invalid_project.join("index.backup.md"),
    };
    let invalid_status = wait_child(invalid_cli.child_mut(), Duration::from_secs(10))
        .expect("actual CLI exits on malformed config within the bound");
    assert!(
        !invalid_status.success(),
        "malformed config is rejected by actual CLI: {invalid_status}"
    );
    drop(invalid_cli);
}

#[cfg(unix)]
#[test]
fn changed_config_cannot_select_a_generated_preview_markdown_source() {
    use std::os::unix::fs::symlink;

    let temp = TempDir::new().expect("preview output-input fixture");
    let project = temp.path().join("project");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
        &project,
    );
    let config_path = project.join("config.json");
    let managed_parent = temp.path().join("preview-managed-parent");
    let redirected_parent = temp.path().join("redirected-preview-parent");
    let output_alias = temp.path().join("preview-output-parent-alias");
    fs::create_dir(&managed_parent).expect("create original output parent");
    fs::create_dir(&redirected_parent).expect("create alternate output parent");
    symlink(&managed_parent, &output_alias).expect("create initial output-parent symlink");
    let output_path = output_alias.join("preview");
    let options = ServeOptions::new(BuildOptions::new(&config_path, &output_path))
        .with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let (service, events) = RunningPreview::start(options);
    let ready = match events.recv_timeout(Duration::from_secs(60)) {
        Ok(event) => event,
        Err(error) => panic!(
            "preview did not reach Ready ({error}); service result: {:?}",
            service.stop()
        ),
    };
    let (address, site_root) = match ready {
        PreviewEvent::Ready {
            address, site_root, ..
        } => (address, site_root),
        other => panic!("expected Ready, got {other:?}"),
    };
    let generated_markdown = site_root
        .parent()
        .expect("build output parent")
        .join("source/pages/2f.md");
    assert!(
        generated_markdown.is_file(),
        "real generated Markdown exists"
    );
    let generated_bytes = fs::read(&generated_markdown).expect("read generated input sentinel");
    let alias = project.join("content/preview-output.md");
    symlink(&generated_markdown, &alias).expect("link authored alias into managed output");
    fs::remove_file(&output_alias).expect("remove initial output alias");
    symlink(&redirected_parent, &output_alias).expect("retarget output parent after Ready");

    let original_config = fs::read(&config_path).expect("read original project config");
    let mut config: serde_json::Value =
        serde_json::from_slice(&original_config).expect("parse original config");
    config["pages"][0]["source"] = serde_json::Value::String("content/preview-output.md".into());
    fs::write(
        &config_path,
        serde_json::to_vec_pretty(&config).expect("serialize changed config"),
    )
    .expect("select generated Markdown through an authored symlink");
    let failed = wait_event(&events, |event| {
        matches!(event, PreviewEvent::BuildFailed { .. })
    });
    assert!(matches!(failed, PreviewEvent::BuildFailed { .. }));
    let (headers, body) = request(address, "/", "GET");
    assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
    assert!(String::from_utf8_lossy(&body).contains("Observatory Catalog"));
    assert_eq!(
        fs::read(&generated_markdown).expect("generated Markdown remains readable"),
        generated_bytes,
        "the guard rejected the managed source without altering it"
    );
    assert!(
        !matches!(
            events.recv_timeout(Duration::from_millis(1_000)),
            Ok(PreviewEvent::BuildFailed { .. })
        ),
        "unchanged forbidden selection does not loop"
    );

    fs::remove_file(&output_alias).expect("remove redirected output alias");
    symlink(&managed_parent, &output_alias).expect("restore original output parent");
    fs::write(&config_path, original_config).expect("repair original config selection");
    wait_event(&events, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    let (repaired_headers, _) = request(address, "/", "GET");
    assert!(
        repaired_headers.starts_with("HTTP/1.1 200"),
        "{repaired_headers}"
    );
    service
        .stop()
        .expect("preview stops and releases its lease");
}

#[cfg(unix)]
#[test]
fn output_alias_parent_segments_bind_generated_input_rejection_to_physical_root() {
    use std::os::unix::fs::symlink;

    let temp = TempDir::new().expect("output spelling live-preview fixture");
    let project = temp.path().join("project");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
        &project,
    );
    let physical = project.join("physical");
    fs::create_dir_all(physical.join("subdir")).expect("create real output parent");
    symlink(physical.join("subdir"), project.join("alias"))
        .expect("create directory alias used by output spelling");
    let config_path = project.join("config.json");
    let assets_root = project.join("author-assets");
    fs::create_dir_all(assets_root.join("output-parent"))
        .expect("create selected asset root and alias target");
    fs::write(assets_root.join("attachment.csv"), b"id,value\n1,asset\n")
        .expect("write authored attachment");
    let requested = project.join("alias/../preview");
    let physical_output = physical.join("preview");
    let options = ServeOptions::new(BuildOptions::new(&config_path, &requested))
        .with_assets(assets_root.clone())
        .with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let (service, events) = RunningPreview::start(options);
    let ready = wait_event(&events, |event| matches!(event, PreviewEvent::Ready { .. }));
    let (address, site_root) = match ready {
        PreviewEvent::Ready {
            address, site_root, ..
        } => (address, site_root),
        other => panic!("expected Ready, got {other:?}"),
    };
    assert_eq!(
        site_root
            .ancestors()
            .find(|path| path.join(".akibiyori-preview-state").is_dir())
            .unwrap(),
        physical_output.canonicalize().unwrap()
    );
    let generated = site_root.parent().unwrap().join("source/pages/2f.md");
    assert!(generated.is_file(), "actual generated Markdown exists");

    let original_config = fs::read(&config_path).unwrap();
    let mut changed: serde_json::Value = serde_json::from_slice(&original_config).unwrap();
    let canonical_project = project.canonicalize().unwrap();
    changed["pages"][0]["source"] = serde_json::Value::String(
        generated
            .strip_prefix(&canonical_project)
            .expect("generated input is inside project root")
            .to_string_lossy()
            .into_owned(),
    );
    fs::write(&config_path, serde_json::to_vec_pretty(&changed).unwrap()).unwrap();
    let failure = wait_event(&events, |event| {
        matches!(event, PreviewEvent::BuildFailed { .. })
    });
    assert!(matches!(failure, PreviewEvent::BuildFailed { .. }));
    let (headers, body) = request(address, "/", "GET");
    assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
    assert!(String::from_utf8_lossy(&body).contains("Observatory Catalog"));
    assert!(
        !matches!(
            events.recv_timeout(Duration::from_secs(1)),
            Ok(PreviewEvent::BuildFailed { .. })
        ),
        "unchanged forbidden selection settles without a repeated build"
    );
    fs::write(&config_path, original_config).expect("restore valid authored selection");
    wait_event(&events, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });

    // Retarget the caller's output spelling into the selected assets tree.
    // The session remains bound to physical_output, so this valid page edit
    // must publish without treating the still-separate assets as overlapping.
    fs::remove_file(project.join("alias")).expect("remove original output alias");
    symlink(assets_root.join("output-parent"), project.join("alias"))
        .expect("retarget output alias into assets tree");
    let page = project.join("content/index.md");
    fs::write(
        &page,
        "# Bound output remains fixed\n\nAttachment stays valid.\n",
    )
    .expect("edit Markdown after output alias retarget");
    wait_event(&events, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    let (attachment_headers, attachment_body) = request(address, "/assets/attachment.csv", "GET");
    assert!(
        attachment_headers.starts_with("HTTP/1.1 200"),
        "{attachment_headers}"
    );
    assert_eq!(attachment_body, b"id,value\n1,asset\n");
    assert_eq!(
        site_root
            .ancestors()
            .find(|path| path.join(".akibiyori-preview-state").is_dir())
            .unwrap(),
        physical_output.canonicalize().unwrap(),
        "output alias retarget cannot change the original publication authority"
    );
    service.stop().expect("release output owner after recovery");
}

#[cfg(unix)]
#[test]
fn retargeted_asset_parent_fails_closed_and_restoring_bound_path_recovers() {
    use std::os::unix::fs::symlink;

    let temp = TempDir::new().expect("asset retarget live-preview fixture");
    let project = temp.path().join("project");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
        &project,
    );
    let first_root = temp.path().join("A/subdir");
    let second_root = temp.path().join("B/subdir");
    fs::create_dir_all(&first_root).expect("create originally bound assets");
    fs::create_dir_all(&second_root).expect("create replacement assets");
    fs::write(first_root.join("first.csv"), b"bound,asset\n").expect("write bound asset");
    fs::write(
        second_root.join("replacement-only.csv"),
        b"other,referent\n",
    )
    .expect("write replacement-only asset");
    let alias = temp.path().join("asset-alias");
    symlink(temp.path().join("A"), &alias).expect("select original asset parent");
    let assets = alias.join("subdir");
    let options = ServeOptions::new(BuildOptions::new(
        project.join("config.json"),
        temp.path().join("preview"),
    ))
    .with_assets(assets.clone())
    .with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let (service, events) = RunningPreview::start(options);
    let ready = wait_event(&events, |event| matches!(event, PreviewEvent::Ready { .. }));
    let address = match ready {
        PreviewEvent::Ready { address, .. } => address,
        other => panic!("expected Ready, got {other:?}"),
    };
    let (initial_headers, initial_body) = request(address, "/assets/first.csv", "GET");
    assert!(
        initial_headers.starts_with("HTTP/1.1 200"),
        "{initial_headers}"
    );
    assert_eq!(initial_body, b"bound,asset\n");

    fs::remove_file(&alias).expect("remove original parent alias");
    symlink(temp.path().join("B"), &alias).expect("retarget assets to another physical root");
    let failed = wait_event(&events, |event| {
        matches!(event, PreviewEvent::BuildFailed { .. })
    });
    assert!(matches!(failed, PreviewEvent::BuildFailed { .. }));
    let (last_good_headers, last_good_body) = request(address, "/assets/first.csv", "GET");
    assert!(
        last_good_headers.starts_with("HTTP/1.1 200"),
        "{last_good_headers}"
    );
    assert_eq!(last_good_body, b"bound,asset\n");
    let (replacement_headers, _) = request(address, "/assets/replacement-only.csv", "GET");
    assert!(
        replacement_headers.starts_with("HTTP/1.1 404"),
        "{replacement_headers}"
    );
    assert!(
        !matches!(
            events.recv_timeout(Duration::from_secs(1)),
            Ok(PreviewEvent::BuildFailed { .. })
        ),
        "an unchanged rejected asset target does not cause repeated builds"
    );

    fs::remove_file(&alias).expect("remove redirected asset alias");
    symlink(temp.path().join("A"), &alias).expect("restore originally bound physical path");
    wait_event(&events, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });

    // A retargeted parent plus a selected-root leaf symlink back to the
    // originally bound directory is still invalid for the logical asset role.
    fs::remove_dir_all(&second_root).expect("remove replacement asset directory");
    symlink(&first_root, &second_root).expect("make replacement leaf link to bound directory");
    fs::remove_file(&alias).expect("remove restored original asset alias");
    symlink(temp.path().join("B"), &alias).expect("retarget parent to same-bound leaf link");
    let leaf_link_failure = wait_event(&events, |event| {
        matches!(event, PreviewEvent::BuildFailed { .. })
    });
    assert!(matches!(
        leaf_link_failure,
        PreviewEvent::BuildFailed { .. }
    ));
    let (leaf_link_headers, leaf_link_body) = request(address, "/assets/first.csv", "GET");
    assert!(
        leaf_link_headers.starts_with("HTTP/1.1 200"),
        "{leaf_link_headers}"
    );
    assert_eq!(leaf_link_body, b"bound,asset\n");
    fs::remove_file(&alias).expect("remove same-bound leaf alias");
    symlink(temp.path().join("A"), &alias).expect("restore original parent after leaf-link case");
    fs::remove_file(&second_root).expect("remove rejected leaf link");
    fs::create_dir(&second_root).expect("restore replacement directory for later phases");
    fs::write(
        second_root.join("replacement-only.csv"),
        b"other,referent\n",
    )
    .expect("restore replacement asset fixture");
    wait_event(&events, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });

    fs::remove_dir_all(&first_root).expect("remove same-path assets directory");
    let missing = wait_event(&events, |event| {
        matches!(event, PreviewEvent::BuildFailed { .. })
    });
    assert!(matches!(missing, PreviewEvent::BuildFailed { .. }));
    fs::create_dir_all(&first_root).expect("recreate assets at the bound physical path");
    fs::write(first_root.join("first.csv"), b"bound,asset\n")
        .expect("restore asset membership at the same path");
    wait_event(&events, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    service
        .stop()
        .expect("release preview after asset recovery");
}

#[cfg(unix)]
#[test]
fn external_markdown_referent_and_config_symlink_lexical_parent_are_observed() {
    use std::os::unix::fs::symlink;

    let temp = TempDir::new().expect("preview fixture root");
    let project = temp.path().join("project");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
        &project,
    );
    let external = temp.path().join("external-notes.md");
    fs::write(&external, "# External version one\n").expect("write external Markdown");
    let external_second = temp.path().join("external-notes-second.md");
    fs::write(&external_second, "# External version two\n")
        .expect("write same-length second Markdown target");
    let original_mtime = fs::metadata(&external)
        .expect("stat first Markdown target")
        .modified()
        .expect("read first Markdown timestamp");
    std::fs::File::options()
        .write(true)
        .open(&external_second)
        .expect("open second Markdown target")
        .set_times(std::fs::FileTimes::new().set_modified(original_mtime))
        .expect("match second Markdown target timestamp");
    assert_eq!(
        fs::metadata(&external).unwrap().len(),
        fs::metadata(&external_second).unwrap().len(),
        "retargeted Markdown has equal length"
    );
    assert_eq!(
        fs::metadata(&external).unwrap().modified().unwrap(),
        fs::metadata(&external_second).unwrap().modified().unwrap(),
        "retargeted Markdown has equal modification time"
    );
    let external_link = project.join("content/external.md");
    symlink(&external, &external_link).expect("link project Markdown to external referent");
    let external_contract = temp.path().join("external-contract.json");
    let contract_path = project.join("contracts/catalog.json");
    fs::copy(&contract_path, &external_contract).expect("copy contract to outside input root");
    fs::remove_file(&contract_path).expect("replace in-project contract with a symlink");
    symlink(&external_contract, &contract_path).expect("link contract to outside referent");
    let config = project.join("config.json");
    let mut config_value: serde_json::Value =
        serde_json::from_slice(&fs::read(&config).expect("read project config"))
            .expect("parse project config");
    config_value["pages"][0]["source"] = serde_json::Value::String("content/external.md".into());
    fs::write(
        &config,
        serde_json::to_vec_pretty(&config_value).expect("encode config"),
    )
    .expect("point authored page at external referent");

    let lexical_a = temp.path().join("caller-a");
    let lexical_b = temp.path().join("caller-b");
    fs::create_dir(&lexical_a).expect("create first lexical config parent");
    fs::create_dir(&lexical_b).expect("create second lexical config parent");
    symlink(&config, lexical_a.join("config.json")).expect("symlink first config path");
    symlink(&config, lexical_b.join("config.json")).expect("symlink second config path");
    symlink(project.join("content"), lexical_a.join("content"))
        .expect("link first lexical content root");
    symlink(project.join("contracts"), lexical_a.join("contracts"))
        .expect("link first lexical contract root");
    symlink(project.join("content"), lexical_b.join("content"))
        .expect("link second lexical content root");
    symlink(project.join("contracts"), lexical_b.join("contracts"))
        .expect("link second lexical contract root");

    let output = temp.path().join("preview");
    let options = ServeOptions::new(BuildOptions::new(lexical_a.join("config.json"), &output))
        .with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let (service, event_rx) = RunningPreview::start(options);
    let ready = match event_rx.recv_timeout(Duration::from_secs(60)) {
        Ok(event) => event,
        Err(error) => panic!(
            "preview did not reach Ready ({error}); service result: {:?}",
            service.stop()
        ),
    };
    let address = match ready {
        PreviewEvent::Ready { address, .. } => address,
        other => panic!("expected Ready, got {other:?}"),
    };
    let (_, initial) = request(address, "/", "GET");
    assert!(String::from_utf8_lossy(&initial).contains("External version one"));
    fs::remove_file(&external_link).expect("remove old Markdown symlink");
    symlink(&external_second, &external_link).expect("retarget Markdown symlink after Ready");
    wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    let (_, updated) = request(address, "/", "GET");
    assert!(String::from_utf8_lossy(&updated).contains("External version two"));
    let mut contract_value: serde_json::Value =
        serde_json::from_slice(&fs::read(&external_contract).expect("read external contract"))
            .expect("parse external contract");
    contract_value["paths"]["/observations/{observation_id}"]["get"]["summary"] =
        serde_json::Value::String("External Contract Edit".into());
    fs::write(
        &external_contract,
        serde_json::to_vec_pretty(&contract_value).expect("encode external contract"),
    )
    .expect("edit outside contract referent");
    wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    let (_, operation) = request(address, "/reference/read-observation/", "GET");
    assert!(String::from_utf8_lossy(&operation).contains("External Contract Edit"));
    service.stop().expect("first lexical service stops cleanly");

    let second = ServeOptions::new(BuildOptions::new(lexical_b.join("config.json"), &output))
        .without_watch();
    let events = std::cell::Cell::new(0);
    let error = serve(&second, &PreviewControl::default(), |_| {
        events.set(events.get() + 1)
    })
    .expect_err("same config symlink target with a different lexical parent is a different owner");
    assert!(
        error
            .to_string()
            .contains("different config input root or base path")
    );
    assert_eq!(events.get(), 0, "lexical owner refusal emits no events");
}

#[test]
fn initial_failure_returns_without_events_and_releases_preview_lease() {
    let temp = TempDir::new().expect("preview fixture root");
    let project = temp.path().join("project");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
        &project,
    );
    let config = project.join("config.json");
    let original = fs::read(&config).expect("read valid config");
    fs::write(&config, b"not valid JSON").expect("introduce invalid initial config");
    let output = temp.path().join("preview");
    let watched = ServeOptions::new(BuildOptions::new(&config, &output))
        .with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let watched_events = std::cell::Cell::new(0);
    let watched_error = serve(&watched, &PreviewControl::default(), |_| {
        watched_events.set(watched_events.get() + 1)
    })
    .expect_err("watched initial build error returns synchronously");
    assert!(watched_error.to_string().contains("config"));
    assert_eq!(
        watched_events.get(),
        0,
        "watched initial failure emits no Ready or BuildFailed event"
    );

    let options = ServeOptions::new(BuildOptions::new(&config, &output))
        .without_watch()
        .with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let control = PreviewControl::default();
    let events = std::cell::Cell::new(0);
    let error = serve(&options, &control, |_| events.set(events.get() + 1))
        .expect_err("missing config fails initial build");
    assert!(error.to_string().contains("config"));
    assert_eq!(events.get(), 0, "initial failure emits no events");

    fs::write(&config, original).expect("repair config at same identity");
    let valid = ServeOptions::new(BuildOptions::new(&config, &output))
        .without_watch()
        .with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let (worker, ready_rx) = RunningPreview::start(valid);
    let site_root = loop {
        match ready_rx.recv_timeout(Duration::from_secs(60)) {
            Ok(PreviewEvent::Ready { site_root, .. }) => break site_root,
            Ok(_) => continue,
            Err(error) => panic!(
                "valid retry did not reach Ready ({error}); service result: {:?}",
                worker.stop()
            ),
        }
    };
    worker.stop().expect("valid retry acquires released lease");

    let retained_index = site_root.join("index.html");
    let previous_bytes = fs::read(&retained_index).expect("read last successful site");
    let mut mismatched_build = BuildOptions::new(&config, &output);
    mismatched_build.base_path = "/different-preview".into();
    let mismatched = ServeOptions::new(mismatched_build).without_watch();
    let mismatch_events = std::cell::Cell::new(0);
    let mismatch_error = serve(&mismatched, &PreviewControl::default(), |_| {
        mismatch_events.set(mismatch_events.get() + 1)
    })
    .expect_err("a different base path cannot reuse the managed output");
    assert!(
        mismatch_error
            .to_string()
            .contains("different config input root or base path")
    );
    assert_eq!(mismatch_events.get(), 0, "owner refusal emits no events");

    fs::write(&config, b"not valid JSON").expect("make restart config invalid");
    let invalid = ServeOptions::new(BuildOptions::new(&config, &output))
        .without_watch()
        .with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let no_events = std::cell::Cell::new(0);
    let error = serve(&invalid, &PreviewControl::default(), |_| {
        no_events.set(no_events.get() + 1)
    })
    .expect_err("invalid restart fails before Ready");
    assert!(error.to_string().contains("config"));
    assert_eq!(no_events.get(), 0, "failed restart emits no events");
    assert_eq!(
        fs::read(&retained_index).expect("last successful tree survives failed restart"),
        previous_bytes
    );
}

#[test]
fn initial_pipeline_failure_after_listener_and_watcher_setup_releases_resources() {
    let temp = TempDir::new().expect("pipeline failure fixture");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory");
    for watch in [true, false] {
        let project = temp.path().join(if watch { "watched" } else { "no-watch" });
        copy_tree(&source, &project);
        let config = project.join("config.json");
        let value: serde_json::Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        let contract = project.join(value["contracts"][0]["path"].as_str().unwrap());
        let original_contract = fs::read(&contract).expect("read valid contract");
        let page = project.join("content/index.md");
        let output = temp.path().join(if watch {
            "watched-output"
        } else {
            "no-watch-output"
        });
        let port_probe = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .expect("reserve an actual loopback port for restart identity");
        let address = port_probe.local_addr().unwrap();
        drop(port_probe);
        let seed_options =
            ServeOptions::new(BuildOptions::new(&config, &output)).with_address(address);
        let mut options = seed_options.clone();
        if !watch {
            options = options.without_watch();
        }

        // Seed the same owned output with real successful G1 and G2 heads.
        let (first_service, first_events) = RunningPreview::start(seed_options);
        let ready = wait_event(&first_events, |event| {
            matches!(event, PreviewEvent::Ready { .. })
        });
        let g1_site_root = match ready {
            PreviewEvent::Ready {
                address: bound,
                site_root,
                ..
            } if bound == address => site_root,
            other => panic!("expected G1 Ready on {address}, got {other:?}"),
        };
        fs::write(&page, "# Prior successful head G2\n\nSecond generation.\n")
            .expect("edit real Markdown to build G2");
        let g2_site_root = match wait_event(&first_events, |event| {
            matches!(event, PreviewEvent::Rebuilt { .. })
        }) {
            PreviewEvent::Rebuilt { site_root } => site_root,
            other => panic!("expected G2 rebuild, got {other:?}"),
        };
        first_service.stop().expect("stop after committing G2");
        let heads_path = output.join(".akibiyori-preview-state/heads.json");
        let prior_heads: serde_json::Value =
            serde_json::from_slice(&fs::read(&heads_path).unwrap()).unwrap();
        let g2_id = prior_heads["current"].as_str().unwrap().to_owned();
        let g1_id = prior_heads["previous"].as_str().unwrap().to_owned();
        assert_ne!(g1_id, g2_id);
        assert!(g1_site_root.join("index.html").is_file());
        assert!(g2_site_root.join("index.html").is_file());
        let marker_path = |id: &str| {
            output
                .join(".akibiyori-preview-state/generations")
                .join(id)
                .join(".generation.json")
        };
        let g1_marker_bytes = fs::read(marker_path(&g1_id)).expect("read G1 marker");
        let g2_marker_bytes = fs::read(marker_path(&g2_id)).expect("read G2 marker");
        let g1_index_bytes = fs::read(g1_site_root.join("index.html")).expect("read G1 index");
        let g2_index_bytes = fs::read(g2_site_root.join("index.html")).expect("read G2 index");

        fs::write(&contract, b"not a valid OpenAPI document").expect("corrupt contract body");
        let event_count = std::cell::Cell::new(0);
        let error = serve(&options, &PreviewControl::default(), |_| {
            event_count.set(event_count.get() + 1)
        })
        .expect_err("invalid contract fails the initial real generation");
        assert!(
            error.to_string().contains("contract") || error.to_string().contains("JSON"),
            "pipeline error should identify the invalid real contract: {error}"
        );
        assert_eq!(event_count.get(), 0, "initial failures emit no events");
        let heads: serde_json::Value =
            serde_json::from_slice(&fs::read(&heads_path).unwrap()).unwrap();
        assert_eq!(heads["current"], prior_heads["current"]);
        assert_eq!(heads["previous"], prior_heads["previous"]);
        assert_eq!(fs::read(marker_path(&g1_id)).unwrap(), g1_marker_bytes);
        assert_eq!(fs::read(marker_path(&g2_id)).unwrap(), g2_marker_bytes);
        assert_eq!(
            fs::read(g1_site_root.join("index.html")).unwrap(),
            g1_index_bytes
        );
        assert_eq!(
            fs::read(g2_site_root.join("index.html")).unwrap(),
            g2_index_bytes
        );
        let failed_id = heads["latest_failed"].as_str().expect("latest-failed ID");
        assert_ne!(failed_id, g1_id);
        assert_ne!(failed_id, g2_id);
        let owner_id =
            serde_json::from_slice::<serde_json::Value>(&g1_marker_bytes).unwrap()["owner_id"]
                .as_str()
                .unwrap()
                .to_owned();
        let failed_marker_bytes =
            fs::read(marker_path(failed_id)).expect("read latest-failed marker");
        let failed_marker: serde_json::Value =
            serde_json::from_slice(&failed_marker_bytes).unwrap();
        assert_eq!(failed_marker["version"], 1);
        assert_eq!(failed_marker["owner_id"], owner_id);
        assert_eq!(failed_marker["generation_id"], failed_id);

        let mut rebound = None;
        for _ in 0..50 {
            if let Ok(listener) = TcpListener::bind(address) {
                rebound = Some(listener);
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        drop(rebound.expect("same fixed address is bindable after initial failure"));

        fs::write(&contract, original_contract).expect("repair contract at same path");
        let (service, events) = RunningPreview::start(options);
        let ready = wait_event(&events, |event| matches!(event, PreviewEvent::Ready { .. }));
        assert!(matches!(ready, PreviewEvent::Ready { address: bound, .. } if bound == address));
        service
            .stop()
            .expect("same-port repaired restart proves listener and lease were released");
    }
}

#[test]
fn occupied_preview_port_returns_without_events_and_releases_output_lease() {
    let temp = TempDir::new().expect("preview fixture root");
    let project = temp.path().join("project");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
        &project,
    );
    let occupied = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .expect("reserve actual loopback port");
    let address = occupied.local_addr().expect("read occupied address");
    let output = temp.path().join("preview");
    let options = ServeOptions::new(BuildOptions::new(project.join("config.json"), &output))
        .without_watch()
        .with_address(address);
    let events = std::cell::Cell::new(0);
    let error = serve(&options, &PreviewControl::default(), |_| {
        events.set(events.get() + 1)
    })
    .expect_err("occupied listener port fails");
    assert!(error.to_string().contains("failed to bind preview address"));
    assert_eq!(events.get(), 0, "bind failure emits no Ready event");
    drop(occupied);

    let retry = ServeOptions::new(BuildOptions::new(project.join("config.json"), &output))
        .without_watch()
        .with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let (service, service_events) = RunningPreview::start(retry);
    let ready = match service_events.recv_timeout(Duration::from_secs(60)) {
        Ok(event) => event,
        Err(error) => panic!(
            "port-conflict retry did not reach Ready ({error}); service result: {:?}",
            service.stop()
        ),
    };
    assert!(matches!(ready, PreviewEvent::Ready { .. }));
    service
        .stop()
        .expect("retry acquires released preview lease");
}

#[test]
fn raw_existing_parent_dot_segments_work_and_regular_file_parent_paths_fail_before_mutation() {
    let temp = TempDir::new().expect("raw path semantics fixture");
    let project = temp.path().join("project");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
        &project,
    );
    let project_work = project.join("work");
    let output_work = temp.path().join("work");
    fs::create_dir(&project_work).unwrap();
    fs::create_dir(&output_work).unwrap();
    let raw_config = project_work.join("..").join("config.json");
    let raw_output = output_work.join("..").join("preview");
    let options = ServeOptions::new(BuildOptions::new(raw_config, raw_output))
        .without_watch()
        .with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let (service, events) = RunningPreview::start(options);
    assert!(matches!(
        wait_event(&events, |event| matches!(event, PreviewEvent::Ready { .. })),
        PreviewEvent::Ready { .. }
    ));
    service
        .stop()
        .expect("stop preview with valid raw work/.. paths");

    let blocker = temp.path().join("regular-file");
    fs::write(&blocker, b"not a directory").unwrap();
    let blocked_config = blocker.join("..").join("config.json");
    let blocked_config_output = temp.path().join("blocked-config-output");
    fs::create_dir(&blocked_config_output).unwrap();
    let sentinel = blocked_config_output.join("keep.txt");
    fs::write(&sentinel, b"preserve me").unwrap();
    let config_events = std::cell::Cell::new(0);
    let config_error = serve(
        &ServeOptions::new(BuildOptions::new(&blocked_config, &blocked_config_output))
            .without_watch(),
        &PreviewControl::default(),
        |_| config_events.set(config_events.get() + 1),
    )
    .expect_err("regular file/../config is rejected");
    assert!(
        config_error.to_string().contains("config")
            || config_error.to_string().contains("Not a directory")
    );
    assert_eq!(config_events.get(), 0);
    assert_eq!(fs::read(&sentinel).unwrap(), b"preserve me");

    let blocked_output = blocker.join("..").join("blocked-preview");
    let output_events = std::cell::Cell::new(0);
    let output_error = serve(
        &ServeOptions::new(BuildOptions::new(
            project.join("config.json"),
            &blocked_output,
        ))
        .without_watch(),
        &PreviewControl::default(),
        |_| output_events.set(output_events.get() + 1),
    )
    .expect_err("regular file/../output is rejected");
    assert!(
        output_error.to_string().contains("Not a directory")
            || output_error.to_string().contains("preview output")
    );
    assert_eq!(output_events.get(), 0);
    assert!(!temp.path().join("blocked-preview").exists());
}

#[test]
fn immediate_ready_edit_and_missing_asset_root_recover_from_real_inputs() {
    let temp = TempDir::new().expect("preview fixture root");
    let project = temp.path().join("project");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
        &project,
    );
    let assets = temp.path().join("author-assets");
    fs::create_dir(&assets).expect("create authored asset root");
    fs::write(assets.join("first.txt"), "first asset").expect("write initial asset");

    let config = project.join("config.json");
    let page = project.join("content/index.md");
    let options = ServeOptions::new(BuildOptions::new(&config, temp.path().join("preview")))
        .with_assets(assets.clone())
        .with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let (worker, event_rx) = RunningPreview::start(options.clone());

    let ready = match event_rx.recv_timeout(Duration::from_secs(60)) {
        Ok(event) => event,
        Err(error) => panic!(
            "preview did not reach Ready ({error}); service result: {:?}",
            worker.stop()
        ),
    };
    assert!(matches!(ready, PreviewEvent::Ready { .. }), "{ready:?}");
    let address = match ready {
        PreviewEvent::Ready { address, .. } => address,
        _ => unreachable!(),
    };
    let duplicate_events = std::cell::Cell::new(0);
    let duplicate = serve(&options, &PreviewControl::default(), |_| {
        duplicate_events.set(duplicate_events.get() + 1)
    })
    .expect_err("an active output lease cannot be acquired twice");
    assert!(duplicate.to_string().contains("already in use"));
    assert_eq!(duplicate_events.get(), 0, "lease refusal emits no events");

    // Mutate immediately after Ready: the event must already mean the watcher
    // graph and real HTTP route are live, rather than requiring a settling delay.
    fs::write(&page, "# Immediate Ready edit\n\nA fresh observation.\n")
        .expect("edit page immediately after Ready");
    wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    let (_, body) = request(address, "/", "GET");
    assert!(String::from_utf8_lossy(&body).contains("Immediate Ready edit"));

    fs::remove_dir_all(&assets).expect("remove selected asset root");
    let failure = wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::BuildFailed { .. })
    });
    assert!(matches!(failure, PreviewEvent::BuildFailed { .. }));
    let (_, body) = request(address, "/", "GET");
    assert!(String::from_utf8_lossy(&body).contains("Immediate Ready edit"));

    fs::create_dir(&assets).expect("restore selected asset root");
    fs::write(assets.join("second.txt"), "recovered asset").expect("write restored asset");
    wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    let (_, body) = request(address, "/assets/second.txt", "GET");
    assert_eq!(body, b"recovered asset");

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let outside_assets = temp.path().join("outside-assets");
        fs::create_dir(&outside_assets).expect("create outside asset directory");
        fs::write(outside_assets.join("secret.csv"), b"outside sentinel")
            .expect("write outside asset sentinel");
        let held_assets = temp.path().join("author-assets-held");
        fs::rename(&assets, &held_assets).expect("hold selected asset root");
        symlink(&outside_assets, &assets).expect("replace asset root with forbidden link");
        let failure = wait_event(&event_rx, |event| {
            matches!(event, PreviewEvent::BuildFailed { .. })
        });
        assert!(matches!(failure, PreviewEvent::BuildFailed { .. }));
        let (outside_headers, outside_body) = request(address, "/assets/secret.csv", "GET");
        assert!(
            outside_headers.starts_with("HTTP/1.1 404"),
            "{outside_headers}"
        );
        assert_ne!(outside_body, b"outside sentinel");

        fs::remove_file(&assets).expect("remove forbidden selected-root symlink");
        fs::rename(&held_assets, &assets).expect("restore real selected asset root");
        wait_event(&event_rx, |event| {
            matches!(event, PreviewEvent::Rebuilt { .. })
        });
    }

    worker.stop().expect("service stopped cleanly");
}

#[test]
fn service_retires_superseded_missing_body_paths_and_recovers_current_c() {
    fn select_missing_page(config: &Path, staging: &Path, source: &str) {
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(config).unwrap()).unwrap();
        value["pages"][0]["source"] = serde_json::Value::String(source.to_owned());
        fs::write(staging, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
        fs::rename(staging, config).expect("atomically select complete config");
    }

    fn assert_quiet(events: &PreviewEvents, duration: Duration) {
        match events.recv_timeout(duration) {
            Ok(PreviewEvent::BuildFailed { message }) => {
                panic!("unchanged current C emitted another BuildFailed: {message}")
            }
            Ok(PreviewEvent::Rebuilt { site_root }) => {
                panic!(
                    "unchanged current C rebuilt unexpectedly: {}",
                    site_root.display()
                )
            }
            Ok(other) => panic!("unexpected event while expecting quiet: {other:?}"),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(error) => panic!("preview event stream ended during quiet window: {error}"),
        }
    }

    let temp = TempDir::new().expect("superseded missing-path service fixture");
    let project = temp.path().join("project");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
        &project,
    );
    let config = project.join("config.json");
    let staging = project.join("config.next.json");
    let missing_a = project.join("content/a/page.md");
    let missing_b = project.join("content/b/page.md");
    let missing_c = project.join("content/c/page.md");
    for path in [&missing_a, &missing_b, &missing_c] {
        fs::create_dir_all(path.parent().unwrap()).expect("create distinct existing parent");
    }
    let options = ServeOptions::new(BuildOptions::new(&config, temp.path().join("preview")))
        .with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let (service, events) = RunningPreview::start(options);
    let ready = wait_event(&events, |event| matches!(event, PreviewEvent::Ready { .. }));
    let address = match ready {
        PreviewEvent::Ready { address, .. } => address,
        other => panic!("expected initial Ready, got {other:?}"),
    };

    for path in [
        "content/a/page.md",
        "content/b/page.md",
        "content/c/page.md",
    ] {
        select_missing_page(&config, &staging, path);
        let failed = wait_event(&events, |event| {
            matches!(event, PreviewEvent::BuildFailed { .. })
        });
        assert!(matches!(failed, PreviewEvent::BuildFailed { .. }));
        let (headers, body) = request(address, "/", "GET");
        assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
        assert!(String::from_utf8_lossy(&body).contains("Observatory Catalog"));
    }

    // The monotonic watcher reconciliation deadline is <=1s, and these
    // unchanged windows include multiple opportunities independent of hints.
    assert_quiet(&events, Duration::from_millis(2300));
    fs::write(&missing_a, "# Superseded A\n").expect("create a superseded failed input");
    assert_quiet(&events, Duration::from_millis(1300));

    fs::write(&missing_c, "# Current C Recovery\n\nC is now available.\n")
        .expect("create current C without another config edit");
    match events
        .recv_timeout(Duration::from_secs(60))
        .expect("current C rebuild event")
    {
        PreviewEvent::Rebuilt { .. } => {}
        other => panic!("expected current C Rebuilt, got {other:?}"),
    }
    let (headers, body) = request(address, "/", "GET");
    assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
    assert!(String::from_utf8_lossy(&body).contains("Current C Recovery"));
    service
        .stop()
        .expect("stop service after current C recovery");
}

#[cfg(unix)]
#[test]
fn preview_state_symlink_refusal_preserves_external_sentinels() {
    let temp = TempDir::new().expect("preview fixture root");
    let project = temp.path().join("project");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
        &project,
    );
    let output = temp.path().join("preview");
    let outside = temp.path().join("outside-state");
    fs::create_dir(&output).expect("create output root");
    fs::create_dir(&outside).expect("create external sentinel directory");
    let sentinel = outside.join("sentinel");
    fs::write(&sentinel, b"preserve outside bytes").expect("write sentinel");
    std::os::unix::fs::symlink(&outside, output.join(".akibiyori-preview-state"))
        .expect("make preview state a symlink");

    let options =
        ServeOptions::new(BuildOptions::new(project.join("config.json"), &output)).without_watch();
    let error = serve(&options, &PreviewControl::default(), |_| {})
        .expect_err("state symlink must be refused before mutation");
    assert!(
        error.to_string().contains("real directory"),
        "unexpected state refusal: {error}"
    );
    assert_eq!(
        fs::read(&sentinel).expect("read external sentinel"),
        b"preserve outside bytes"
    );
    assert_eq!(
        fs::read_dir(&outside)
            .expect("enumerate outside state")
            .count(),
        1,
        "refusal creates no external files"
    );
}

#[cfg(unix)]
#[test]
fn preview_control_symlinks_and_unmarked_state_are_refused_without_external_mutation() {
    use std::os::unix::fs::symlink;

    let temp = TempDir::new().expect("preview fixture root");
    let project = temp.path().join("project");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
        &project,
    );
    for control in ["owner.json", "preview.lock", "heads.json", "generations"] {
        let output = temp.path().join(format!("preview-{control}"));
        let state = output.join(".akibiyori-preview-state");
        fs::create_dir_all(&state).expect("create preview control directory");
        let external = temp.path().join(format!("outside-{control}"));
        fs::create_dir(&external).expect("create external sentinel directory");
        let sentinel = external.join("sentinel");
        fs::write(&sentinel, b"control target stays untouched").expect("write sentinel");
        let target = if control == "generations" {
            external.clone()
        } else {
            sentinel.clone()
        };
        symlink(target, state.join(control)).expect("symlink managed control entry");
        let options = ServeOptions::new(BuildOptions::new(project.join("config.json"), &output))
            .without_watch();
        let error = serve(&options, &PreviewControl::default(), |_| {})
            .expect_err("preview must refuse a symlinked control path");
        assert!(
            error.to_string().contains("symlink") || error.to_string().contains("real"),
            "{control}: {error}"
        );
        assert_eq!(
            fs::read(&sentinel).expect("read outside sentinel"),
            b"control target stays untouched"
        );
        assert_eq!(
            fs::read_dir(&external)
                .expect("enumerate outside target")
                .count(),
            1,
            "refusal created no external files for {control}"
        );
    }

    let dangling_output = temp.path().join("preview-dangling-owner");
    let dangling_state = dangling_output.join(".akibiyori-preview-state");
    fs::create_dir_all(&dangling_state).expect("create dangling owner state");
    symlink(
        temp.path().join("absent-owner-target"),
        dangling_state.join("owner.json"),
    )
    .expect("create dangling control symlink");
    let dangling = ServeOptions::new(BuildOptions::new(
        project.join("config.json"),
        &dangling_output,
    ))
    .without_watch();
    assert!(
        serve(&dangling, &PreviewControl::default(), |_| {}).is_err(),
        "dangling controls are refused"
    );
    assert!(
        !temp.path().join("absent-owner-target").exists(),
        "dangling link target was not created"
    );

    let unmarked_output = temp.path().join("preview-unmarked");
    let unmarked_state = unmarked_output.join(".akibiyori-preview-state");
    fs::create_dir_all(&unmarked_state).expect("create unmarked preview state");
    let marker = unmarked_state.join("unrecognized-data");
    fs::write(&marker, b"preserve unowned data").expect("write unowned state sentinel");
    let unmarked = ServeOptions::new(BuildOptions::new(
        project.join("config.json"),
        &unmarked_output,
    ))
    .without_watch();
    assert!(
        serve(&unmarked, &PreviewControl::default(), |_| {}).is_err(),
        "nonempty unmarked state is refused"
    );
    assert_eq!(
        fs::read(&marker).expect("unowned state remains"),
        b"preserve unowned data"
    );
}

#[test]
fn callback_panic_unwinds_after_releasing_http_worker_and_output_lease() {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let temp = TempDir::new().expect("preview fixture root");
    let project = temp.path().join("project");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
        &project,
    );
    let output = temp.path().join("preview");
    let options = ServeOptions::new(BuildOptions::new(project.join("config.json"), &output))
        .without_watch()
        .with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let control = PreviewControl::default();
    let panic_result = catch_unwind(AssertUnwindSafe(|| {
        let _ = serve(&options, &control, |event| {
            if matches!(event, PreviewEvent::Ready { .. }) {
                panic!("intentional observer panic for cleanup oracle");
            }
        });
    }));
    assert!(
        panic_result.is_err(),
        "observer panic propagates to the caller"
    );

    let (worker, event_rx) = RunningPreview::start(options);
    let ready = match event_rx.recv_timeout(Duration::from_secs(60)) {
        Ok(event) => event,
        Err(error) => panic!(
            "retry after callback panic did not reach Ready ({error}); service result: {:?}",
            worker.stop()
        ),
    };
    assert!(matches!(ready, PreviewEvent::Ready { .. }));
    worker
        .stop()
        .expect("retry acquires the released output lease");
}

#[test]
fn continuous_untracked_project_events_do_not_starve_authored_edits_or_cancel() {
    let temp = TempDir::new().expect("preview fixture root");
    let project = temp.path().join("project");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
        &project,
    );
    let page = project.join("content/index.md");
    let options = ServeOptions::new(BuildOptions::new(
        project.join("config.json"),
        temp.path().join("preview"),
    ))
    .with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let (service, event_rx) = RunningPreview::start(options);
    let ready = match event_rx.recv_timeout(Duration::from_secs(60)) {
        Ok(event) => event,
        Err(error) => panic!(
            "preview did not reach Ready ({error}); service result: {:?}",
            service.stop()
        ),
    };
    assert!(matches!(ready, PreviewEvent::Ready { .. }));

    let noise = NoiseWriter::start(project.clone());
    thread::sleep(Duration::from_millis(50));
    fs::write(&page, "# Edit during noisy events\n")
        .expect("write authored edit while unrelated events continue");
    wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    service.control.cancel();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !service
        .worker
        .as_ref()
        .expect("service worker is present")
        .is_finished()
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        service
            .worker
            .as_ref()
            .expect("service worker is present")
            .is_finished(),
        "cancellation completes while unrelated events continue"
    );
    noise.stop();
    service
        .stop()
        .expect("service cancels under continuous events");
}

#[test]
fn same_length_same_mtime_ready_callback_edit_is_published() {
    use std::fs::File;

    let temp = TempDir::new().expect("preview fixture root");
    let project = temp.path().join("project");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
        &project,
    );
    let page = project.join("content/index.md");
    let before = fs::read(&page).expect("read initial page bytes");
    let original_mtime = fs::metadata(&page)
        .expect("read initial metadata")
        .modified()
        .expect("read original mtime");
    let replacement = vec![b'X'; before.len()];
    let config = project.join("config.json");
    let options = ServeOptions::new(BuildOptions::new(&config, temp.path().join("preview")))
        .with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let callback_page = page.clone();
    let callback_replacement = replacement.clone();
    let (service, service_events) = RunningPreview::start_with(options, move |event| {
        if matches!(event, PreviewEvent::Ready { .. }) {
            fs::write(&callback_page, &callback_replacement)
                .expect("change input from the Ready callback");
            File::options()
                .write(true)
                .open(&callback_page)
                .expect("open changed page")
                .set_times(std::fs::FileTimes::new().set_modified(original_mtime))
                .expect("restore page mtime before callback returns");
        }
    });
    let ready = match service_events.recv_timeout(Duration::from_secs(60)) {
        Ok(event) => event,
        Err(error) => panic!(
            "preview did not reach Ready ({error}); service result: {:?}",
            service.stop()
        ),
    };
    let address = match ready {
        PreviewEvent::Ready { address, .. } => address,
        _ => unreachable!(),
    };
    wait_event(&service_events, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    let (_, body) = request(address, "/", "GET");
    assert!(
        String::from_utf8_lossy(&body).contains("XXXXXXXXXXXXXXXX"),
        "published body contains same-stamp edit"
    );
    service.stop().expect("service stops cleanly");
}

#[test]
#[ignore = "host-dependent build-phase window diagnostic; follow-up was not verified in the default run"]
fn generated_source_edit_before_initial_site_index_is_followed_up_without_another_write() {
    let temp = TempDir::new().expect("build-phase preview fixture");
    let project = temp.path().join("project");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
        &project,
    );
    let page = project.join("content/index.md");
    let output = temp.path().join("preview-output");
    let repeated =
        "The observatory records stable weather measurements for its public catalog.\n\n"
            .repeat(40_000);
    fs::write(&page, format!("# Build phase A marker\n\n{repeated}"))
        .expect("write large valid phase-A Markdown");
    let options = ServeOptions::new(BuildOptions::new(
        project.join("config.json"),
        output.clone(),
    ))
    .with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let (service, events) = RunningPreview::start(options);
    let writer_page = page.clone();
    let writer_output = output.clone();
    let writer = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(60);
        let state = writer_output.join(".akibiyori-preview-state/generations");
        while Instant::now() < deadline {
            if let Ok(generations) = fs::read_dir(&state) {
                for generation in generations.flatten() {
                    let build = generation.path().join("build");
                    let generated = build.join("source/pages/2f.md");
                    if fs::read(&generated).is_ok_and(|bytes| {
                        bytes
                            .windows(b"Build phase A marker".len())
                            .any(|window| window == b"Build phase A marker")
                    }) && !build.join("site/index.html").exists()
                    {
                        let repeated = "The observatory records stable weather measurements for its public catalog.\n\n"
                            .repeat(40_000);
                        fs::write(
                            &writer_page,
                            format!("# Build phase B marker\n\n{repeated}"),
                        )
                        .expect("write phase-B authored input while site index is absent");
                        return true;
                    }
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        false
    });
    let ready = match events.recv_timeout(Duration::from_secs(90)) {
        Ok(event) => event,
        Err(error) => panic!(
            "preview did not reach Ready ({error}); service result: {:?}",
            service.stop()
        ),
    };
    let (address, first_root) = match ready {
        PreviewEvent::Ready {
            address, site_root, ..
        } => (address, site_root),
        other => panic!("expected initial Ready, got {other:?}"),
    };
    assert!(
        writer.join().expect("phase-B writer thread joins"),
        "writer observed generated phase A while no site index existed"
    );
    let (_, first_body) = request(address, "/", "GET");
    assert!(
        String::from_utf8_lossy(&first_body).contains("Build phase A marker"),
        "first published generation came from the already-generated A source"
    );
    let rebuilt = wait_event(&events, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    let second_root = match rebuilt {
        PreviewEvent::Rebuilt { site_root } => site_root,
        _ => unreachable!(),
    };
    assert_ne!(first_root, second_root);
    let (_, second_body) = request(address, "/", "GET");
    assert!(
        String::from_utf8_lossy(&second_body).contains("Build phase B marker"),
        "the real build-time edit receives a follow-up with no further source write"
    );
    service
        .stop()
        .expect("preview stops after the real follow-up");
}

#[test]
fn cancellation_during_real_retired_generation_prune_keeps_committed_heads() {
    let temp = TempDir::new().expect("late cancellation fixture");
    let project = temp.path().join("project");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
        &project,
    );
    let page = project.join("content/index.md");
    let output = temp.path().join("preview-output");
    let options = ServeOptions::new(BuildOptions::new(
        project.join("config.json"),
        output.clone(),
    ))
    .with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let (service, events) = RunningPreview::start(options);
    let ready = events
        .recv_timeout(Duration::from_secs(60))
        .expect("initial generation reaches Ready");
    let first_root = match ready {
        PreviewEvent::Ready { site_root, .. } => site_root,
        other => panic!("expected initial Ready, got {other:?}"),
    };
    let first_generation = first_root
        .ancestors()
        .find(|path| path.join(".generation.json").is_file())
        .expect("find actual generation marker")
        .to_path_buf();

    fs::write(&page, b"# Second complete generation\n\nFirst edit.\n")
        .expect("write first generation edit");
    let second = wait_event(&events, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    let second_root = match second {
        PreviewEvent::Rebuilt { site_root } => site_root,
        _ => unreachable!(),
    };
    let second_generation = second_root
        .ancestors()
        .find(|path| path.join(".generation.json").is_file())
        .expect("find second actual generation marker")
        .to_path_buf();
    assert_ne!(first_generation, second_generation);

    let payload = first_generation.join("cancel-phase-payload");
    fs::create_dir(&payload).expect("create task-owned prune payload directory");
    const FILES: usize = 8_000;
    for index in 0..FILES {
        fs::write(payload.join(format!("{index:05}.bin")), [index as u8; 256])
            .expect("write bounded prune phase payload");
    }
    let state = first_generation
        .parent()
        .and_then(Path::parent)
        .expect("find preview state directory");
    let heads_path = state.join("heads.json");

    fs::write(&page, b"# Third complete generation\n\nSecond edit.\n")
        .expect("write second generation edit");
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut count_at_cancel = 0usize;
    while Instant::now() < deadline {
        let count = fs::read_dir(&payload)
            .map(|entries| entries.filter_map(Result::ok).count())
            .unwrap_or(0);
        if count > 0 && count < FILES {
            count_at_cancel = count;
            service.control.cancel();
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    assert!(
        count_at_cancel > 0 && count_at_cancel < FILES,
        "observed real partial remove_dir_all progress before cancellation: {count_at_cancel}/{FILES}"
    );
    let count_after_cancel_return = fs::read_dir(&payload)
        .map(|entries| entries.filter_map(Result::ok).count())
        .unwrap_or(0);
    assert!(
        count_after_cancel_return > 0,
        "the real prune payload still exists when PreviewControl::cancel returns"
    );
    service
        .stop()
        .expect("cancellation joins service after synchronous prune");

    let heads: serde_json::Value =
        serde_json::from_slice(&fs::read(&heads_path).expect("read committed preview heads"))
            .expect("parse actual preview heads record");
    let current = heads["current"].as_str().expect("current generation head");
    let previous = heads["previous"]
        .as_str()
        .expect("previous generation head");
    assert_ne!(current, previous);
    for head in [current, previous] {
        let generation = state.join("generations").join(head);
        assert!(generation.is_dir(), "committed generation remains: {head}");
        assert!(generation.join(".generation.json").is_file());
    }
    assert!(
        !matches!(events.try_recv(), Ok(PreviewEvent::Rebuilt { .. })),
        "the success committed during cancellation was not announced or published"
    );
    assert!(
        count_at_cancel > 0,
        "payload still existed when cancellation was requested"
    );
}

#[test]
fn cancellation_during_initial_success_prune_commits_heads_without_ready() {
    let temp = TempDir::new().expect("initial prune cancellation fixture");
    let project = temp.path().join("project");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
        &project,
    );
    let page = project.join("content/index.md");
    let output = temp.path().join("preview-output");
    let options = ServeOptions::new(BuildOptions::new(
        project.join("config.json"),
        output.clone(),
    ))
    .with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));

    let (first_service, first_events) = RunningPreview::start(options.clone());
    let first_ready = wait_event(&first_events, |event| {
        matches!(event, PreviewEvent::Ready { .. })
    });
    let first_root = match first_ready {
        PreviewEvent::Ready { site_root, .. } => site_root,
        other => panic!("expected initial Ready, got {other:?}"),
    };
    fs::write(&page, b"# Generation two\n\nRestart prune setup.\n").unwrap();
    let second = wait_event(&first_events, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    assert!(matches!(second, PreviewEvent::Rebuilt { .. }));
    let first_generation = first_root
        .ancestors()
        .find(|path| path.join(".generation.json").is_file())
        .unwrap()
        .to_path_buf();
    first_service.stop().expect("stop after G2 committed");

    let payload = first_generation.join("initial-prune-payload");
    fs::create_dir(&payload).expect("create old G1 payload");
    const FILES: usize = 8_000;
    for index in 0..FILES {
        fs::write(payload.join(format!("{index:05}.bin")), [index as u8; 256])
            .expect("populate bounded G1 payload");
    }
    let state = first_generation.parent().and_then(Path::parent).unwrap();
    let prior_heads: serde_json::Value =
        serde_json::from_slice(&fs::read(state.join("heads.json")).unwrap()).unwrap();
    assert_eq!(
        prior_heads["previous"],
        first_generation
            .file_name()
            .unwrap()
            .to_string_lossy()
            .as_ref()
    );

    let (restart, restart_events) = RunningPreview::start(options.clone());
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut partial = 0usize;
    while Instant::now() < deadline {
        let count = fs::read_dir(&payload)
            .map(|entries| entries.filter_map(Result::ok).count())
            .unwrap_or(0);
        if count > 0 && count < FILES {
            partial = count;
            restart.control.cancel();
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    assert!(
        partial > 0 && partial < FILES,
        "initial success pruned real G1 payload: {partial}/{FILES}"
    );
    let payload_after_cancel = fs::read_dir(&payload)
        .map(|entries| entries.filter_map(Result::ok).count())
        .unwrap_or(0);
    assert!(
        payload_after_cancel > 0,
        "G1 payload remains when cancel returns"
    );
    restart
        .stop()
        .expect("initial prune cancellation joins service");
    let queued_after_join = restart_events.drain_queued();
    assert!(
        queued_after_join.is_empty(),
        "the cancelled initial attempt emitted no Ready/Rebuilt event: {queued_after_join:?}"
    );
    let heads: serde_json::Value =
        serde_json::from_slice(&fs::read(state.join("heads.json")).unwrap()).unwrap();
    assert_ne!(heads["current"], heads["previous"]);
    assert!(heads["latest_failed"].is_null());
    assert!(
        !first_generation.exists(),
        "the successfully pruned G1 is retired"
    );

    let (retry, retry_events) = RunningPreview::start(options);
    wait_event(&retry_events, |event| {
        matches!(event, PreviewEvent::Ready { .. })
    });
    retry
        .stop()
        .expect("initial-cancel path releases output lease");
}

#[test]
fn pinned_retired_generation_survives_stalled_peer_and_cancel_joins_after_peer_close() {
    use std::fs::File;

    const LARGE_RESPONSE_BYTES: u64 = 128 * 1024 * 1024;
    let temp = TempDir::new().expect("preview fixture root");
    let project = temp.path().join("project");
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory"),
        &project,
    );
    let assets = temp.path().join("author-assets");
    fs::create_dir(&assets).expect("create asset tree");
    File::create(assets.join("large.bin"))
        .expect("create large response")
        .set_len(LARGE_RESPONSE_BYTES)
        .expect("size large response");
    let page = project.join("content/index.md");
    let output_root = temp.path().join("preview");
    let options = ServeOptions::new(BuildOptions::new(
        project.join("config.json"),
        output_root.clone(),
    ))
    .with_assets(assets)
    .with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let diagnostic_origin = Instant::now();
    eprintln!(
        "[linux-arm-rebuild] phase=initial-ready:start elapsed={:?}",
        diagnostic_origin.elapsed()
    );
    let (service, events) = RunningPreview::start(options.clone());
    let ready = match events.recv_timeout(Duration::from_secs(90)) {
        Ok(event) => event,
        Err(error) => panic!(
            "preview did not reach Ready ({error}); service result: {:?}",
            service.stop()
        ),
    };
    let (address, initial_root) = match ready {
        PreviewEvent::Ready {
            address, site_root, ..
        } => (address, site_root),
        _ => unreachable!(),
    };
    eprintln!(
        "[linux-arm-rebuild] phase=initial-ready:end elapsed={:?}",
        diagnostic_origin.elapsed()
    );

    let stalled = open_stalled_response(address, "/assets/large.bin");
    eprintln!(
        "[linux-arm-rebuild] phase=first-rebuild:start elapsed={:?}",
        diagnostic_origin.elapsed()
    );
    fs::write(&page, "# First replacement while response is pinned\n")
        .expect("edit input during stalled response");
    wait_event(&events, |event| {
        eprintln!(
            "[linux-arm-rebuild] phase=first-rebuild:event elapsed={:?} event={event:?}",
            diagnostic_origin.elapsed()
        );
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    eprintln!(
        "[linux-arm-rebuild] phase=first-rebuild:end elapsed={:?}",
        diagnostic_origin.elapsed()
    );
    eprintln!(
        "[linux-arm-rebuild] phase=second-rebuild:start elapsed={:?}",
        diagnostic_origin.elapsed()
    );
    fs::write(&page, "# Second replacement while response is pinned\n")
        .expect("edit input again during stalled response");
    wait_event(&events, |event| {
        eprintln!(
            "[linux-arm-rebuild] phase=second-rebuild:event elapsed={:?} event={event:?}",
            diagnostic_origin.elapsed()
        );
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    eprintln!(
        "[linux-arm-rebuild] phase=second-rebuild:end elapsed={:?}",
        diagnostic_origin.elapsed()
    );
    assert!(
        initial_root.is_dir(),
        "request-pinned retired generation survives beyond current and previous heads"
    );

    drop(stalled);
    eprintln!(
        "[linux-arm-rebuild] phase=final-rebuild:start elapsed={:?}",
        diagnostic_origin.elapsed()
    );
    fs::write(&page, "# Final replacement after peer closes\n")
        .expect("edit input after releasing stalled response");
    let latest = wait_event(&events, |event| {
        eprintln!(
            "[linux-arm-rebuild] phase=final-rebuild:event elapsed={:?} event={event:?}",
            diagnostic_origin.elapsed()
        );
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    eprintln!(
        "[linux-arm-rebuild] phase=final-rebuild:end elapsed={:?}",
        diagnostic_origin.elapsed()
    );
    assert!(matches!(latest, PreviewEvent::Rebuilt { .. }));
    assert!(
        !initial_root.exists(),
        "released retired generation is pruned on the next publication"
    );
    let (_, latest_body) = request(address, "/", "GET");
    assert!(String::from_utf8_lossy(&latest_body).contains("Final replacement"));

    let cancel_peer = open_stalled_response(address, "/assets/large.bin");
    eprintln!(
        "[linux-arm-rebuild] phase=cancel-with-peer:start elapsed={:?}",
        diagnostic_origin.elapsed()
    );
    service.control.cancel();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !service
        .worker
        .as_ref()
        .expect("service worker is present")
        .is_finished()
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !service
            .worker
            .as_ref()
            .expect("service worker is present")
            .is_finished(),
        "shutdown waits for the active synchronous HTTP response"
    );
    eprintln!(
        "[linux-arm-rebuild] phase=cancel-with-peer:end elapsed={:?}",
        diagnostic_origin.elapsed()
    );
    drop(cancel_peer);
    eprintln!(
        "[linux-arm-rebuild] phase=service-join:start elapsed={:?}",
        diagnostic_origin.elapsed()
    );
    service
        .stop()
        .expect("service joins after the peer disconnects");
    eprintln!(
        "[linux-arm-rebuild] phase=service-join:end elapsed={:?}",
        diagnostic_origin.elapsed()
    );

    eprintln!(
        "[linux-arm-rebuild] phase=retry-start:start elapsed={:?}",
        diagnostic_origin.elapsed()
    );
    let (retry, retry_events) = RunningPreview::start(options);
    eprintln!(
        "[linux-arm-rebuild] phase=retry-ready:start elapsed={:?}",
        diagnostic_origin.elapsed()
    );
    let retried = match retry_events.recv_timeout(Duration::from_secs(90)) {
        Ok(event) => event,
        Err(error) => {
            let completion_before_cancel = retry_events.completion_description();
            let progress_before_cancel = preview_progress(&output_root);
            let stop_after_cancel = retry.stop();
            panic!(
                "retry did not reach Ready ({error}); completion before cancel: {completion_before_cancel}; output progress before cancel: {progress_before_cancel}; stop result after cancellation/join: {stop_after_cancel:?}"
            );
        }
    };
    assert!(matches!(retried, PreviewEvent::Ready { .. }));
    eprintln!(
        "[linux-arm-rebuild] phase=retry-ready:end elapsed={:?}",
        diagnostic_origin.elapsed()
    );
    eprintln!(
        "[linux-arm-rebuild] phase=retry-stop:start elapsed={:?}",
        diagnostic_origin.elapsed()
    );
    retry
        .stop()
        .expect("retry stops after proving lease release");
    eprintln!(
        "[linux-arm-rebuild] phase=retry-stop:end elapsed={:?}",
        diagnostic_origin.elapsed()
    );
}
