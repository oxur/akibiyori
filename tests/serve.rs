#![cfg(feature = "live-preview")]

use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use akibiyori::{BuildOptions, PreviewControl, PreviewEvent, ServeOptions, serve};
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
            let content_length = header_text
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            let expected = if method == "HEAD" { 0 } else { content_length };
            if bytes.len() >= split + 4 + expected {
                break split;
            }
        }
    };
    (
        String::from_utf8_lossy(&bytes[..split]).into_owned(),
        bytes[split + 4..].to_vec(),
    )
}

fn wait_event(
    receiver: &mpsc::Receiver<PreviewEvent>,
    predicate: impl Fn(&PreviewEvent) -> bool,
) -> PreviewEvent {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let event = receiver
            .recv_timeout(remaining)
            .expect("preview event before deadline");
        if predicate(&event) {
            return event;
        }
    }
}

#[test]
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
    let mut build = BuildOptions::new(config, temp.path().join("preview"));
    build.base_path = "/docs".into();
    let options =
        ServeOptions::new(build).with_address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let control = PreviewControl::default();
    let thread_control = control.clone();
    let (event_tx, event_rx) = mpsc::channel();
    let service = thread::spawn(move || {
        serve(&options, &thread_control, |event| {
            let _ = event_tx.send(event);
        })
    });

    let ready = wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::Ready { .. })
    });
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
        let outside = temp.path().join("outside-secret.txt");
        fs::write(&outside, "secret").expect("write outside sentinel");
        std::os::unix::fs::symlink(&outside, site_root.join("leak"))
            .expect("create escape symlink");
        let (escape_headers, _) = request(address, "/docs/leak", "GET");
        assert!(
            escape_headers.starts_with("HTTP/1.1 404"),
            "{escape_headers}"
        );
    }

    let original = fs::read(&page).expect("read authored page");
    fs::remove_file(&page).expect("remove authored page to produce a real build failure");
    eprintln!("wait initial BuildFailed");
    let initial_failure = wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::BuildFailed { .. })
    });
    eprintln!("got initial failure {initial_failure:?}");
    let (last_good_headers, last_good_body) = request(address, "/docs/", "GET");
    eprintln!("got last good response");
    assert!(last_good_headers.starts_with("HTTP/1.1 200"));
    assert!(String::from_utf8_lossy(&last_good_body).contains("Observatory Catalog"));
    fs::write(&page, original).expect("restore authored page");
    eprintln!("wait restored-page Rebuilt");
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
        eprintln!("wait failed declaration {missing}");
        let failure = wait_event(&event_rx, |event| {
            matches!(event, PreviewEvent::BuildFailed { .. })
        });
        assert!(matches!(failure, PreviewEvent::BuildFailed { .. }));
    }
    fs::write(project.join("content/missing-b.md"), "# Recovered page\n")
        .expect("create current missing dependency");
    eprintln!("wait missing-b recovery");
    wait_event(&event_rx, |event| {
        matches!(event, PreviewEvent::Rebuilt { .. })
    });
    let generation_dir = output_root.join(".akibiyori-preview-state/generations");
    let owned_generations = fs::read_dir(&generation_dir)
        .expect("read preview generations")
        .count();
    assert!(
        owned_generations <= 4,
        "retained generations remain bounded: {owned_generations}"
    );

    control.cancel();
    service
        .join()
        .expect("service thread did not panic")
        .expect("service stopped cleanly");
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
    let stopped = PreviewControl::default();
    let worker_control = stopped.clone();
    let (ready_tx, ready_rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        serve(&valid, &worker_control, |event| {
            if matches!(event, PreviewEvent::Ready { .. }) {
                let _ = ready_tx.send(());
            }
        })
    });
    ready_rx
        .recv_timeout(Duration::from_secs(60))
        .expect("valid retry reaches Ready");
    stopped.cancel();
    worker
        .join()
        .expect("service thread did not panic")
        .expect("valid retry acquires released lease");
}
