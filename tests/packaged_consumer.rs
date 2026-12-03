use std::collections::BTreeSet;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn checked(output: Output, what: &str) -> Output {
    assert!(
        output.status.success(),
        "{what} failed with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

struct InstalledPreview {
    child: Option<Child>,
    lines: mpsc::Receiver<String>,
    stderr_lines: mpsc::Receiver<String>,
    readers: Vec<JoinHandle<()>>,
}

struct LibraryPreview {
    child: Option<Child>,
    input: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    reader: Option<JoinHandle<()>>,
}

impl LibraryPreview {
    fn start(mut command: Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start external packaged-library preview consumer");
        let input = child.stdin.take().expect("preview control stdin");
        let stdout = child.stdout.take().expect("preview event stdout");
        let (sender, lines) = mpsc::channel();
        let reader = thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|count| count > 0) {
                if sender.send(line.clone()).is_err() {
                    break;
                }
                line.clear();
            }
        });
        Self {
            child: Some(child),
            input: Some(input),
            lines,
            reader: Some(reader),
        }
    }

    fn wait_line(&self, expected: &str) -> String {
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let line = self
                .lines
                .recv_timeout(remaining)
                .unwrap_or_else(|error| panic!("expected {expected} from preview: {error}"));
            if line.starts_with(expected) {
                return line;
            }
            assert!(
                !line.starts_with("PREVIEW_ERROR "),
                "external preview failed: {line}"
            );
        }
    }

    fn ready_url(&self) -> String {
        self.wait_line("READY ")[6..].trim().to_owned()
    }

    fn stop(mut self) {
        let input = self.input.as_mut().expect("preview stdin remains open");
        writeln!(input, "cancel").expect("send public preview cancellation");
        input.flush().expect("flush public preview cancellation");
        let child = self.child.as_mut().expect("preview process is present");
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            if child
                .try_wait()
                .expect("poll packaged preview process")
                .is_some()
            {
                break;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("public PreviewControl cancellation did not stop the preview");
            }
            thread::sleep(Duration::from_millis(20));
        }
        let status = child.wait().expect("collect packaged preview status");
        self.child.take();
        assert!(
            status.success(),
            "library preview exits cleanly after cancellation"
        );
        if let Some(reader) = self.reader.take() {
            reader.join().expect("preview event reader finishes");
        }
    }
}

impl Drop for LibraryPreview {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl InstalledPreview {
    fn start(mut command: Command) -> Self {
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start installed preview CLI");
        let stdout = child.stdout.take().expect("capture preview stdout");
        let stderr = child.stderr.take().expect("capture preview stderr");
        let (sender, lines) = mpsc::channel();
        let stdout_reader = spawn_line_reader(stdout, sender);
        let (stderr_sender, stderr_lines) = mpsc::channel();
        let stderr_reader = spawn_line_reader(stderr, stderr_sender);
        Self {
            child: Some(child),
            lines,
            stderr_lines,
            readers: vec![stdout_reader, stderr_reader],
        }
    }

    fn ready_url(&self) -> String {
        loop {
            let line = self
                .lines
                .recv_timeout(Duration::from_secs(120))
                .expect("installed preview prints Ready before timeout");
            if let Some(url) = line.trim().strip_prefix("preview ready: ") {
                return url.to_owned();
            }
        }
    }

    fn wait_stderr_contains(&self, expected: &str) -> String {
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let line = self
                .stderr_lines
                .recv_timeout(remaining)
                .unwrap_or_else(|error| panic!("expected stderr containing {expected:?}: {error}"));
            if line.contains(expected) {
                return line;
            }
        }
    }

    fn wait_rebuilt_body(
        &self,
        url: &str,
        route: &str,
        expected_body: &str,
        deadline: std::time::Instant,
    ) -> (String, String) {
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for rebuilt {route}"
            );
            let line = self
                .lines
                .recv_timeout(remaining)
                .unwrap_or_else(|error| panic!("expected a rebuilt preview event: {error}"));
            if !line.starts_with("preview rebuilt:") {
                continue;
            }
            let (headers, body) = installed_http_get(url, route);
            if headers.starts_with("HTTP/1.1 200")
                && String::from_utf8_lossy(&body).contains(expected_body)
            {
                return (line, headers);
            }
        }
    }

    fn stop(mut self) {
        let child = self.child.as_mut().expect("preview child is present");
        let interrupt = Command::new("kill")
            .args(["-INT", &child.id().to_string()])
            .status()
            .expect("send real interrupt signal to installed CLI");
        assert!(interrupt.success(), "interrupt signal was delivered");
        let status = child.wait().expect("wait for interrupted preview CLI");
        self.child.take();
        assert!(status.success(), "preview CLI exits cleanly after Ctrl-C");
        for reader in self.readers.drain(..) {
            reader
                .join()
                .expect("installed preview output reader finishes");
        }
    }
}

impl Drop for InstalledPreview {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        for reader in self.readers.drain(..) {
            let _ = reader.join();
        }
    }
}

fn spawn_line_reader<R>(reader: R, sender: mpsc::Sender<String>) -> JoinHandle<()>
where
    R: std::io::Read + Send + 'static,
{
    thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        let mut line = String::new();
        while reader.read_line(&mut line).is_ok_and(|count| count > 0) {
            if sender.send(line.clone()).is_err() {
                break;
            }
            line.clear();
        }
    })
}

fn installed_http_get(url: &str, path: &str) -> (String, Vec<u8>) {
    let authority = url
        .strip_prefix("http://")
        .expect("preview URL uses HTTP")
        .split('/')
        .next()
        .expect("preview URL authority");
    let address: SocketAddr = authority.parse().expect("numeric preview address");
    let mut stream = TcpStream::connect(address).expect("connect to installed preview");
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("set preview response timeout");
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .expect("send installed preview request");
    let mut bytes = Vec::new();
    stream
        .read_to_end(&mut bytes)
        .expect("read installed preview response");
    let split = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP response headers");
    (
        String::from_utf8_lossy(&bytes[..split]).into_owned(),
        bytes[split + 4..].to_vec(),
    )
}

fn cargo() -> OsString {
    env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"))
}

fn native_program(env_name: &str, fallback: &str) -> OsString {
    env::var_os(env_name)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| OsString::from(fallback))
}

fn sha256(path: &Path) -> String {
    let bytes = fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    format!("{:x}", Sha256::digest(bytes))
}

fn inventory(root: &Path) -> (usize, u64) {
    let mut files = 0usize;
    let mut bytes = 0u64;
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            let (nested_files, nested_bytes) = inventory(&path);
            files += nested_files;
            bytes += nested_bytes;
        } else {
            files += 1;
            bytes += fs::metadata(path).unwrap().len();
        }
    }
    (files, bytes)
}

fn tree_hashes(root: &Path) -> Vec<String> {
    fn visit(root: &Path, current: &Path, paths: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(current).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit(root, &path, paths);
            } else {
                paths.push(path.strip_prefix(root).unwrap().to_path_buf());
            }
        }
    }

    let mut paths = Vec::new();
    visit(root, root, &mut paths);
    paths.sort();
    paths
        .into_iter()
        .map(|relative| {
            let digest = Sha256::digest(fs::read(root.join(&relative)).unwrap());
            format!("{digest:x}  {}", relative.display())
        })
        .collect()
}

fn copy_tree(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let from = entry.path();
        let to = destination.join(entry.file_name());
        if from.is_dir() {
            copy_tree(&from, &to);
        } else {
            fs::copy(&from, &to).unwrap_or_else(|error| {
                panic!("copy {} to {}: {error}", from.display(), to.display())
            });
        }
    }
}

fn stage_starter_assets(starter: &Path, served: &Path) {
    let source_assets = starter.join("assets");
    let destination_assets = served.join("assets");
    assert!(
        source_assets.is_dir(),
        "starter provides author-owned assets"
    );
    assert!(
        !destination_assets.exists(),
        "asset staging never overwrites generated or caller-owned files"
    );
    copy_tree(&source_assets, &destination_assets);
    assert_eq!(
        fs::read(source_assets.join("station.svg")).unwrap(),
        fs::read(destination_assets.join("station.svg")).unwrap()
    );
    assert_eq!(
        fs::read(source_assets.join("sample-readings.csv")).unwrap(),
        fs::read(destination_assets.join("sample-readings.csv")).unwrap()
    );
}

fn assert_starter_asset_links(served: &Path) {
    let homepage = fs::read_to_string(served.join("index.html")).expect("read staged homepage");
    assert!(homepage.contains("src=\"assets/station.svg\""));
    let guide_path = served.join("guide/reading-a-reading/index.html");
    let guide = fs::read_to_string(&guide_path).expect("read staged guide");
    assert!(guide.contains("src=\"../../assets/station.svg\""));
    assert!(guide.contains("href=\"../../assets/sample-readings.csv\""));
    assert!(
        guide.contains("sample-readings"),
        "guide includes the sample-readings section anchor"
    );
    assert!(served.join("assets/station.svg").is_file());
    assert!(served.join("assets/sample-readings.csv").is_file());
}

fn command_path(bin: &str, path: &OsStr) -> PathBuf {
    let mut command = Command::new("sh");
    command
        .args(["-c", "command -v akibiyori"])
        .env("PATH", path);
    let output = checked(
        command.output().expect("run command -v"),
        "command -v akibiyori",
    );
    let resolved = String::from_utf8(output.stdout).expect("command -v output UTF-8");
    let resolved = PathBuf::from(resolved.trim());
    assert_eq!(resolved, PathBuf::from(bin));
    resolved
}

fn resolved_native(program: &OsStr, path: &OsStr) -> PathBuf {
    let candidate = Path::new(program);
    if candidate.is_absolute() || candidate.components().count() > 1 {
        return candidate.canonicalize().unwrap_or_else(|error| {
            panic!("resolve native tool {}: {error}", candidate.display())
        });
    }
    let output = Command::new("sh")
        .args(["-c", "command -v \"$1\"", "akibiyori-tool"])
        .arg(program)
        .env("PATH", path)
        .output()
        .expect("resolve actual native executable through PATH");
    let output = checked(output, "command -v native build engine");
    let resolved = String::from_utf8(output.stdout).expect("native executable path UTF-8");
    PathBuf::from(resolved.trim())
        .canonicalize()
        .unwrap_or_else(|error| panic!("canonicalize native executable path: {error}"))
}

fn native_version(program: &Path) -> String {
    let output = Command::new(program)
        .arg("--version")
        .output()
        .unwrap_or_else(|error| panic!("run {} --version: {error}", program.display()));
    let output = checked(output, "native build engine --version");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn built_in_notice_paths() -> [(&'static str, &'static str); 28] {
    [
        ("LICENSE.txt", "LICENSE"),
        ("THIRD_PARTY_NOTICES.txt", "THIRD_PARTY_NOTICES.md"),
        (
            "examples/kubernetes-upstream-LICENSE.txt",
            "examples/kubernetes/upstream/LICENSE",
        ),
        ("examples/petstore-LICENSE.txt", "examples/petstore/LICENSE"),
        (
            "vendor/ammonia-Apache-2.0.txt",
            "theme/vendor/licenses/ammonia-Apache-2.0.txt",
        ),
        (
            "vendor/ammonia-MIT.txt",
            "theme/vendor/licenses/ammonia-MIT.txt",
        ),
        (
            "vendor/fumadocs-MIT.txt",
            "theme/vendor/licenses/fumadocs-MIT.txt",
        ),
        (
            "vendor/fumadocs-typography-MIT.txt",
            "theme/vendor/licenses/fumadocs-typography-MIT.txt",
        ),
        (
            "vendor/geist-OFL.txt",
            "theme/vendor/licenses/geist-OFL.txt",
        ),
        (
            "vendor/jetbrains-mono-OFL.txt",
            "theme/vendor/licenses/jetbrains-mono-OFL.txt",
        ),
        (
            "vendor/lucide-dual-license.txt",
            "theme/vendor/licenses/lucide-dual-license.txt",
        ),
        (
            "vendor/pulldown-cmark-MIT.txt",
            "theme/vendor/licenses/pulldown-cmark-MIT.txt",
        ),
        (
            "vendor/rehype-code-MIT.txt",
            "theme/vendor/licenses/rehype-code-MIT.txt",
        ),
        (
            "vendor/scalar-MIT.txt",
            "theme/vendor/licenses/scalar-MIT.txt",
        ),
        (
            "vendor/syntect-MIT.txt",
            "theme/vendor/licenses/syntect-MIT.txt",
        ),
        (
            "vendor/tailwindcss-animate-MIT.txt",
            "theme/vendor/licenses/tailwindcss-animate-MIT.txt",
        ),
        (
            "pacific/haleiki-MIT.txt",
            "theme/profiles/pacific/licenses/haleiki-MIT.txt",
        ),
        (
            "pacific/ibm-plex-mono-OFL.txt",
            "theme/profiles/pacific/licenses/ibm-plex-mono-OFL.txt",
        ),
        (
            "pacific/newsreader-OFL.txt",
            "theme/profiles/pacific/licenses/newsreader-OFL.txt",
        ),
        (
            "pacific/red-hat-display-OFL.txt",
            "theme/profiles/pacific/licenses/red-hat-display-OFL.txt",
        ),
        (
            "vendor/pagefind-MIT.txt",
            "theme/vendor/licenses/pagefind-MIT.txt",
        ),
        (
            "vendor/svelte-MIT.txt",
            "theme/vendor/licenses/svelte-MIT.txt",
        ),
        (
            "vendor/bcp-47-MIT.txt",
            "theme/vendor/licenses/bcp-47-MIT.txt",
        ),
        (
            "vendor/is-alphabetical-MIT.txt",
            "theme/vendor/licenses/is-alphabetical-MIT.txt",
        ),
        (
            "vendor/is-alphanumerical-MIT.txt",
            "theme/vendor/licenses/is-alphanumerical-MIT.txt",
        ),
        (
            "vendor/is-decimal-MIT.txt",
            "theme/vendor/licenses/is-decimal-MIT.txt",
        ),
        (
            "vendor/adequate-little-templates-MIT.txt",
            "theme/vendor/licenses/adequate-little-templates-MIT.txt",
        ),
        (
            "vendor/mark.js-MIT.txt",
            "theme/vendor/licenses/mark.js-MIT.txt",
        ),
    ]
}

fn assert_emitted_notices_equal_source(emitted_root: &Path, package_source: &Path) {
    for (emitted_relative, source_relative) in built_in_notice_paths() {
        assert_eq!(
            fs::read(
                emitted_root
                    .join("licenses/akibiyori")
                    .join(emitted_relative)
            )
            .unwrap_or_else(|error| panic!("read emitted notice {emitted_relative}: {error}")),
            fs::read(package_source.join(source_relative))
                .unwrap_or_else(|error| panic!("read source notice {source_relative}: {error}")),
            "emitted notice matches packaged source: {emitted_relative}"
        );
    }
}

fn make_packaged_showcase(package_source: &Path, external: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let showcase_root = external.join("showcase");
    let demo_root = showcase_root.join("sites/demo");
    let docs_root = showcase_root.join("sites/docs");
    copy_tree(&package_source.join("examples/starter-site"), &demo_root);
    copy_tree(&package_source.join("examples/starter-site"), &docs_root);

    let mut demo_config: Value = serde_json::from_slice(
        &fs::read(demo_root.join("config.json")).expect("read copied demo configuration"),
    )
    .expect("parse copied demo configuration");
    demo_config["title"] = json!("External Demo");
    fs::write(
        demo_root.join("config.json"),
        serde_json::to_vec_pretty(&demo_config).expect("serialize demo configuration"),
    )
    .expect("write demo configuration");

    let docs_config_path = docs_root.join("config.json");
    let mut docs_config: Value = serde_json::from_slice(
        &fs::read(&docs_config_path).expect("read copied Docs configuration"),
    )
    .expect("parse copied Docs configuration");
    docs_config["title"] = json!("External Manual");
    docs_config["pages"][0]["title"] = json!("External Manual");
    docs_config["pages"][0]["route"] = json!("/docs/");
    docs_config["sidebar_groups"][0]["links"][0]["href"] = json!("/docs/");
    docs_config["sidebar_sections"][0]["href"] = json!("/docs/");
    docs_config["brand_icon"] = json!("assets/icons/brand.png");
    fs::create_dir_all(docs_root.join("assets/icons")).expect("create Docs icon directory");
    fs::copy(
        package_source.join("assets/icons/leaves-x64.png"),
        docs_root.join("assets/icons/brand.png"),
    )
    .expect("copy packaged public PNG brand icon");
    fs::write(
        &docs_config_path,
        serde_json::to_vec_pretty(&docs_config).expect("serialize Docs configuration"),
    )
    .expect("write Docs configuration");
    fs::write(
        docs_root.join("content/index.md"),
        "# External Manual\n\nStart with the [reading guide](/guide/reading-a-reading/) or the [API reference](/reference/).\n",
    )
    .expect("write Docs content with valid absolute routes");

    let manifest_path = showcase_root.join("showcase.json");
    let manifest = json!({
        "version": 1,
        "docs": {"site": "docs", "route": "/docs/", "label": "Manual"},
        "categories": [
            {"id": "demos", "label": "Demonstrations", "site": "demo", "route": "/reference/"}
        ],
        "sites": [
            {
                "id": "demo",
                "label": "Demo API",
                "config": "sites/demo/config.json",
                "mount": "/api",
                "entry_route": "/reference/",
                "category": "demos"
            },
            {
                "id": "docs",
                "label": "Manual",
                "config": "sites/docs/config.json",
                "mount": "/manual",
                "entry_route": "/docs/"
            }
        ]
    });
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).expect("serialize external showcase manifest"),
    )
    .expect("write external showcase manifest");
    (
        manifest_path,
        docs_config_path,
        docs_root.join("content/index.md"),
    )
}

#[test]
fn packaged_archive_installs_and_serves_an_external_consumer() {
    let package_version = env!("CARGO_PKG_VERSION");
    let package_stem = format!("akibiyori-{package_version}");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let clean_status = Command::new("git")
        .args(["status", "--porcelain", "--untracked-files=normal"])
        .current_dir(&manifest_dir)
        .output()
        .expect("inspect candidate worktree before packaging");
    let clean_status = checked(clean_status, "git status before cargo package");
    assert!(
        clean_status.stdout.is_empty(),
        "cargo package evidence must come from a clean committed candidate; status was:\n{}",
        String::from_utf8_lossy(&clean_status.stdout)
    );
    let cargo_target = manifest_dir.join("target/package-check/cargo");
    fs::create_dir_all(&cargo_target).expect("package-check target directory");

    let status = Command::new(cargo())
        .args(["package", "--manifest-path"])
        .arg(manifest_dir.join("Cargo.toml"))
        .args(["--locked", "--offline"])
        .env("CARGO_TARGET_DIR", &cargo_target)
        .current_dir(&manifest_dir)
        .output()
        .expect("spawn actual cargo package");
    checked(status, "cargo package --locked --offline");

    let archive_name = format!("{package_stem}.crate");
    let archive = cargo_target.join("package").join(&archive_name);
    assert!(
        archive.is_file(),
        "Cargo package archive exists: {}",
        archive.display()
    );
    let archive_sha256 = sha256(&archive);
    let artifact_namespace = cargo_target.join("archive-artifacts").join(&archive_sha256);
    fs::create_dir_all(&artifact_namespace).expect("archive-keyed artifact namespace");
    let archive_size = fs::metadata(&archive).expect("archive metadata").len();
    assert!(
        archive_size <= 10_000_000,
        "compressed package is within the intentional 10 MB package-size bound"
    );

    let run_root = tempfile::Builder::new()
        .prefix("akibiyori-package-check-")
        .tempdir()
        .expect("create unique system temporary package run")
        .keep();
    let candidate_archive = run_root.join("candidate").join(&archive_name);
    fs::create_dir_all(candidate_archive.parent().unwrap()).expect("frozen candidate directory");
    fs::copy(&archive, &candidate_archive).expect("preserve package archive for review");
    let extract_root = run_root.join("extract");
    fs::create_dir_all(&extract_root).expect("extract root");
    let tar_list = Command::new("tar")
        .args(["-tzf"])
        .arg(&archive)
        .output()
        .expect("run system tar to list package");
    let tar_list = checked(tar_list, "tar -tzf package");
    let members = String::from_utf8(tar_list.stdout).expect("tar listing UTF-8");
    for excluded in [
        "AGENTS.md",
        ".github/",
        "assets/images/drafts/",
        "tools/preview/",
    ] {
        assert!(
            !members.lines().any(|member| member.contains(excluded)),
            "archive excludes {excluded}"
        );
    }
    assert!(
        members.lines().any(|member| member.ends_with("LICENSE")),
        "first-party license packaged"
    );
    assert!(
        members
            .lines()
            .any(|member| member.ends_with("THIRD_PARTY_NOTICES.md"))
    );
    assert!(
        members
            .lines()
            .any(|member| member.contains("examples/starter-site/config.json"))
    );
    for required in [
        "theme/_layouts/default.liquid",
        "theme/css/akibiyori.css",
        "theme/vendor/fumadocs-reference.css",
        "theme/js/akibiyori-mode.js",
        "theme/profiles/botanist.json",
        "examples/observatory/themes/neutral-example/theme.json",
    ] {
        assert!(
            members.lines().any(|member| member.ends_with(required)),
            "archive contains {required}"
        );
    }

    checked(
        Command::new("tar")
            .args(["-xzf"])
            .arg(&archive)
            .arg("-C")
            .arg(&extract_root)
            .output()
            .expect("extract actual crate with system tar"),
        "tar -xzf package",
    );
    let package_source = extract_root.join(&package_stem);
    assert!(package_source.join("LICENSE").is_file());
    let license = fs::read_to_string(package_source.join("LICENSE")).expect("read package license");
    assert!(license.contains("Copyright (c) 2026 The Akibiyori contributors"));
    assert!(license.contains("Permission is hereby granted"));
    assert!(license.contains("THE SOFTWARE IS PROVIDED"));
    let mut retained_notices = vec![
        PathBuf::from("LICENSE"),
        PathBuf::from("THIRD_PARTY_NOTICES.md"),
        PathBuf::from("examples/kubernetes/upstream/LICENSE"),
        PathBuf::from("examples/petstore/LICENSE"),
    ];
    for license_dir in [
        PathBuf::from("theme/vendor/licenses"),
        PathBuf::from("theme/profiles/pacific/licenses"),
    ] {
        for entry in fs::read_dir(manifest_dir.join(&license_dir)).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                retained_notices.push(path.strip_prefix(&manifest_dir).unwrap().to_path_buf());
            }
        }
    }
    retained_notices.sort();
    assert_eq!(retained_notices.len(), 28, "archive retains all 28 notices");
    for relative in &retained_notices {
        assert_eq!(
            fs::read(manifest_dir.join(relative)).unwrap(),
            fs::read(package_source.join(relative)).unwrap(),
            "packaged notice bytes match tracked source: {}",
            relative.display()
        );
    }
    let package_inventory = inventory(&package_source);
    let notices = fs::read_to_string(package_source.join("THIRD_PARTY_NOTICES.md"))
        .expect("read third-party notices");
    for retained_notice in ["Fumadocs", "Fonts", "Lucide", "Pacific", "Swagger Petstore"] {
        assert!(
            notices.contains(retained_notice),
            "notices include {retained_notice}"
        );
    }

    let install_root = run_root.join("cargo-install-root");
    let install_target = artifact_namespace.join("install");
    checked(
        Command::new(cargo())
            .args(["install", "--path"])
            .arg(&package_source)
            .args(["--locked", "--offline", "--profile", "release", "--root"])
            .arg(&install_root)
            .env("CARGO_TARGET_DIR", &install_target)
            .current_dir(&run_root)
            .output()
            .expect("spawn actual cargo install from extracted archive"),
        "cargo install from extracted archive",
    );
    let installed_bin = install_root.join("bin/akibiyori");
    assert!(installed_bin.is_file(), "installed CLI exists");
    let bin_path = install_root.join("bin");
    let mut installed_paths = vec![bin_path.clone()];
    installed_paths.extend(env::split_paths(&env::var_os("PATH").unwrap_or_default()));
    let installed_path = env::join_paths(installed_paths).expect("installed PATH");
    let command_resolved = command_path(
        installed_bin.to_str().expect("installed binary path UTF-8"),
        &installed_path,
    );
    let version = Command::new("akibiyori")
        .arg("--version")
        .env("PATH", &installed_path)
        .current_dir(&run_root)
        .output()
        .expect("run installed CLI version");
    let version = checked(version, "installed akibiyori --version");
    assert_eq!(
        String::from_utf8_lossy(&version.stdout).trim(),
        format!("akibiyori {package_version}")
    );

    let cli_path = env::join_paths([bin_path.as_os_str()]).expect("isolated installed CLI PATH");
    let absent_native_tools = Command::new("/bin/sh")
        .args([
            "-c",
            "! command -v cobalt >/dev/null && ! command -v pagefind >/dev/null",
        ])
        .env("PATH", &cli_path)
        .output()
        .expect("check installed-only runtime PATH");
    checked(
        absent_native_tools,
        "no external build engines on runtime PATH",
    );
    let host_path = env::var_os("PATH").unwrap_or_default();
    let cobalt = native_program("COBALT", "cobalt");
    let pagefind = native_program("PAGEFIND", "pagefind");
    let cobalt_resolved = resolved_native(&cobalt, &host_path);
    let pagefind_resolved = resolved_native(&pagefind, &host_path);
    let cobalt_version = native_version(&cobalt_resolved);
    let pagefind_version = native_version(&pagefind_resolved);
    let external = run_root.join("consumer");
    let site_source = external.join("input");
    fs::create_dir_all(&site_source).expect("consumer directory");
    let checkout_real = manifest_dir
        .canonicalize()
        .expect("canonical source checkout");
    let package_source_real = package_source
        .canonicalize()
        .expect("canonical extracted package source");
    let external_real = external
        .canonicalize()
        .expect("canonical external consumer");
    assert!(!external_real.starts_with(&checkout_real));
    assert!(!external_real.starts_with(&package_source_real));
    copy_tree(&package_source.join("examples/starter-site"), &site_source);
    let caller_assets = external.join("assets");
    fs::create_dir_all(&caller_assets).expect("create caller-cwd assets directory");
    fs::write(caller_assets.join("download.csv"), b"packaged,preview\n")
        .expect("write caller-cwd preview asset");
    let mut installed_previews = Vec::new();
    for (name, prefix, route) in [
        ("root", None, "/"),
        ("prefix", Some("/package-prefix"), "/package-prefix/"),
    ] {
        let preview_output = external
            .join("target")
            .join(format!("installed-preview-{name}"));
        let mut command = Command::new("akibiyori");
        command
            .args(["serve", "--config"])
            .arg(site_source.join("config.json"))
            .args(["--output"])
            .arg(&preview_output)
            .args([
                "--assets",
                "assets",
                "--host",
                "127.0.0.1",
                "--port",
                "0",
                "--no-watch",
            ]);
        if let Some(prefix) = prefix {
            command.args(["--base-path", prefix]);
        }
        command
            .env("PATH", &cli_path)
            .env_remove("AKIBIYORI_COBALT")
            .env_remove("AKIBIYORI_PAGEFIND")
            .env_remove("COBALT")
            .env_remove("PAGEFIND")
            .env_remove("PAGEFIND_UNSTABLE_INDEX_CHUNK_SIZE")
            .current_dir(&external);
        let preview = InstalledPreview::start(command);
        let url = preview.ready_url();
        assert!(url.ends_with(route), "installed preview Ready URL: {url}");
        let (headers, body) = installed_http_get(&url, route);
        assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
        assert!(String::from_utf8_lossy(&body).contains("Weather"));
        let mut path_discriminators = Vec::new();
        for suffix in ["//reference", "/%2freference"] {
            let path = format!("{}{suffix}", prefix.unwrap_or(""));
            let (bad_headers, bad_body) = installed_http_get(&url, &path);
            assert!(
                bad_headers.starts_with("HTTP/1.1 400"),
                "raw/encoded slash discriminator {path}: {bad_headers}"
            );
            assert!(!bad_headers.to_ascii_lowercase().contains("location:"));
            assert_eq!(bad_body, b"bad request");
            path_discriminators.push(json!({"path": path, "status": 400}));
        }
        if prefix.is_some() {
            let (outside_headers, _) = installed_http_get(&url, "/%2freference");
            assert!(
                outside_headers.starts_with("HTTP/1.1 404"),
                "encoded request outside mounted prefix remains 404: {outside_headers}"
            );
        }
        let asset_path = match prefix {
            Some(prefix) => format!("{prefix}/assets/download.csv"),
            None => "/assets/download.csv".into(),
        };
        let (asset_headers, asset_body) = installed_http_get(&url, &asset_path);
        assert!(asset_headers.starts_with("HTTP/1.1 200"), "{asset_headers}");
        assert_eq!(asset_body, b"packaged,preview\n");
        preview.stop();
        installed_previews.push(json!({
            "kind": name,
            "url": url,
            "output": preview_output,
            "asset_source": caller_assets.clone(),
            "external_build_tools_on_path": false,
            "slash_discriminators": path_discriminators,
            "ctrl_c_exit": true,
        }));
    }
    let mut build_inventories = Vec::new();
    for (name, base_path) in [("root", ""), ("prefix", "/consumer-preview")] {
        let output = external.join("target").join(format!("{name}-build"));
        let mut command = Command::new("akibiyori");
        command
            .args(["build", "--config"])
            .arg(site_source.join("config.json"))
            .args(["--output"])
            .arg(&output);
        if !base_path.is_empty() {
            command.args(["--base-path", base_path]);
        }
        command
            .env("PATH", &cli_path)
            .env_remove("PAGEFIND_UNSTABLE_INDEX_CHUNK_SIZE")
            .current_dir(&external);
        let build_result = checked(
            command
                .output()
                .expect("run installed CLI for external site"),
            "installed CLI external build",
        );
        assert!(
            String::from_utf8_lossy(&build_result.stdout)
                .contains("built 3 authored pages, 1 operation pages, 1 model pages"),
            "installed CLI reports the expected external consumer counts"
        );
        let served = if base_path.is_empty() {
            output.join("site")
        } else {
            output.join("site/consumer-preview")
        };
        stage_starter_assets(&site_source, &served);
        assert_emitted_notices_equal_source(&output.join("source"), &package_source);
        assert_emitted_notices_equal_source(&served, &package_source);
        assert!(served.join("index.html").is_file());
        assert!(served.join("guide/reading-a-reading/index.html").is_file());
        assert!(served.join("reference/index.html").is_file());
        assert!(served.join("reference/readReading/index.html").is_file());
        assert!(
            served
                .join("reference/models/weather/Reading/index.html")
                .is_file()
        );
        assert!(served.join("pagefind/pagefind-entry.json").is_file());
        assert!(served.join("pagefind/pagefind-ui.js").is_file());
        assert!(served.join("pagefind/pagefind-ui.css").is_file());
        assert!(
            fs::read_dir(served.join("pagefind"))
                .expect("Pagefind bundle directory")
                .filter_map(Result::ok)
                .any(|entry| {
                    let name = entry.file_name();
                    name.to_string_lossy().starts_with("wasm.")
                        && entry
                            .path()
                            .extension()
                            .is_some_and(|ext| ext == "pagefind")
                }),
            "Pagefind WebAssembly bundle exists"
        );
        let homepage = fs::read_to_string(served.join("index.html")).expect("read built homepage");
        assert!(homepage.contains("Weather Station"));
        assert!(homepage.contains("data-aki-theme=\"botanist\""));
        assert!(homepage.contains("data-aki-variant=\"botanist-night\""));
        assert!(homepage.contains("<h2>Documentation"));
        assert!(homepage.contains("id=\"aki-mode-picker\""));
        assert!(homepage.contains("<option value=\"system\">System"));
        assert!(homepage.contains("<option value=\"light\">Light"));
        assert!(homepage.contains("<option value=\"dark\">Dark"));
        assert_starter_asset_links(&served);
        let prefix = if base_path.is_empty() { "" } else { base_path };
        assert!(homepage.contains(&format!(
            "data-sidebar-section href=\"{prefix}/\" aria-current=\"true\""
        )));
        assert!(homepage.contains(&format!("href=\"{prefix}/\" data-sidebar-page-link")));
        assert!(homepage.contains("Overview"));
        assert!(homepage.contains(&format!(
            "href=\"{prefix}/guide/reading-a-reading/\" data-sidebar-page-link"
        )));
        assert!(homepage.contains("Reading guide"));
        for asset_url in [
            "css/akibiyori-fonts.css",
            "css/fumadocs-reference.css",
            "css/akibiyori-tokens.css",
            "css/akibiyori.css",
            "css/akibiyori-theme.css",
            "themes/botanist/styles.css",
            "js/akibiyori-mode.js",
            "js/akibiyori-reading.js",
        ] {
            assert!(
                homepage.contains(&format!("href=\"{prefix}/{asset_url}\""))
                    || homepage.contains(&format!("src=\"{prefix}/{asset_url}\"")),
                "page links local asset at {prefix}/{asset_url}"
            );
            assert!(
                served.join(asset_url).is_file(),
                "served asset exists: {asset_url}"
            );
        }
        for font in [
            "fonts/geist-latin.woff2",
            "fonts/jetbrains-mono-latin.woff2",
        ] {
            assert!(served.join(font).is_file(), "served font exists: {font}");
        }
        let search_page =
            fs::read_to_string(served.join("search/index.html")).expect("read search page");
        assert!(search_page.contains(&format!("src=\"{prefix}/js/akibiyori-search.js\"")));
        assert!(served.join("js/akibiyori-search.js").is_file());
        let operation = fs::read_to_string(served.join("reference/readReading/index.html"))
            .expect("read operation page");
        assert!(operation.contains("<h2 class=\"reference-section-heading\">API Reference"));
        assert!(operation.contains(&format!(
            "data-sidebar-section href=\"{prefix}/reference/\" aria-current=\"true\""
        )));
        assert!(operation.contains("Read a station measurement"));
        assert!(operation.contains("readingId"));
        assert!(operation.contains("18.5"));
        assert!(operation.contains(&format!(
            "href=\"{prefix}/reference/models/weather/Reading/\""
        )));
        let model = fs::read_to_string(served.join("reference/models/weather/Reading/index.html"))
            .expect("read model page");
        assert!(model.contains("<h1>Reading</h1>"));
        assert!(model.contains("temperature in degrees Celsius"));
        let manifest: Value = serde_json::from_slice(
            &fs::read(output.join("source/_data/akibiyori-manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest["authored_routes"].as_array().unwrap().len(), 3);
        assert_eq!(manifest["operation_routes"].as_object().unwrap().len(), 1);
        assert_eq!(manifest["model_routes"].as_object().unwrap().len(), 1);
        let theme: Value = serde_json::from_slice(
            &fs::read(output.join("source/_data/akibiyori_theme.json")).unwrap(),
        )
        .unwrap();
        let profiles = theme["profiles"].as_array().unwrap();
        assert_eq!(profiles.len(), 2);
        assert!(
            profiles
                .iter()
                .any(|profile| profile["id"] == "botanist-night")
        );
        assert!(
            profiles
                .iter()
                .any(|profile| profile["id"] == "botanist-day")
        );
        let (source_files, source_bytes) = inventory(&output.join("source"));
        let (site_files, site_bytes) = inventory(&served);
        assert!(source_files >= 20);
        assert!(site_files >= 20);
        println!(
            "consumer-{name}: source_files={source_files} source_bytes={source_bytes} site_files={site_files} site_bytes={site_bytes}"
        );
        build_inventories.push(json!({
            "kind": name,
            "source": output.join("source"),
            "source_file_count": source_files,
            "source_bytes": source_bytes,
            "source_sha256": tree_hashes(&output.join("source")),
            "site": served,
            "site_file_count": site_files,
            "site_bytes": site_bytes,
            "site_sha256": tree_hashes(&served),
        }));
    }

    let explicit_output = external.join("target/explicit-tools-prefix-build");
    let explicit_result = Command::new("akibiyori")
        .args(["build", "--config"])
        .arg(site_source.join("config.json"))
        .args(["--output"])
        .arg(&explicit_output)
        .args(["--base-path", "/explicit-tools", "--cobalt"])
        .arg(&cobalt_resolved)
        .arg("--pagefind")
        .arg(&pagefind_resolved)
        .env("PATH", &cli_path)
        .env_remove("PAGEFIND_UNSTABLE_INDEX_CHUNK_SIZE")
        .current_dir(&external)
        .output()
        .expect("run installed CLI with explicit actual executables");
    checked(
        explicit_result,
        "installed CLI explicit external-tool prefix build",
    );
    let explicit_served = explicit_output.join("site/explicit-tools");
    assert!(explicit_served.join("index.html").is_file());
    assert!(
        explicit_served
            .join("pagefind/pagefind-entry.json")
            .is_file()
    );
    assert!(explicit_served.join("pagefind/pagefind-ui.js").is_file());
    assert!(explicit_served.join("pagefind/pagefind-ui.css").is_file());
    assert!(
        fs::read_dir(explicit_served.join("pagefind"))
            .expect("explicit Pagefind bundle directory")
            .filter_map(Result::ok)
            .any(|entry| {
                let name = entry.file_name();
                name.to_string_lossy().starts_with("wasm.")
                    && entry
                        .path()
                        .extension()
                        .is_some_and(|ext| ext == "pagefind")
            }),
        "explicit Pagefind WebAssembly bundle exists"
    );

    let demo_config_path = site_source.join("config-all-themes.json");
    let mut demo_config: Value =
        serde_json::from_slice(&fs::read(site_source.join("config.json")).unwrap()).unwrap();
    demo_config["theme"] = json!({
        "catalog": [
            {"builtin":"fumadocs"}, {"builtin":"neutral-example"}, {"builtin":"house"},
            {"builtin":"forest"}, {"builtin":"botanist"}, {"builtin":"pacific"}
        ],
        "deploy": {"dark":"botanist-night", "light":"botanist-day"},
        "presentation":"demo", "demo_default":"fumadocs-dark", "mode":"system"
    });
    fs::write(
        &demo_config_path,
        serde_json::to_vec_pretty(&demo_config).unwrap(),
    )
    .unwrap();
    let all_families_source = external.join("target/all-families-source");
    let mut generate = Command::new("akibiyori");
    generate
        .args(["generate", "--config"])
        .arg(&demo_config_path)
        .args(["--output"])
        .arg(&all_families_source)
        .args(["--theme-mode", "demo"])
        .env("PATH", &cli_path)
        .current_dir(&external);
    checked(
        generate
            .output()
            .expect("generate installed all-family source"),
        "installed CLI all-family generation",
    );
    let theme_data: Value = serde_json::from_slice(
        &fs::read(all_families_source.join("_data/akibiyori_theme.json")).unwrap(),
    )
    .unwrap();
    let profiles = theme_data["profiles"].as_array().unwrap();
    assert_eq!(profiles.len(), 18);
    let families: BTreeSet<&str> = profiles
        .iter()
        .map(|profile| profile["family"].as_str().unwrap())
        .collect();
    assert_eq!(
        families,
        BTreeSet::from([
            "fumadocs",
            "neutral-example",
            "house",
            "forest",
            "botanist",
            "pacific"
        ])
    );
    let theme_css = fs::read_to_string(all_families_source.join("css/akibiyori-theme.css"))
        .expect("read generated profile CSS");
    for profile in [
        "maple-mist-light",
        "maple-mist-dark",
        "golden-hour-light",
        "golden-hour-dark",
        "ember-ink-light",
        "ember-ink-dark",
    ] {
        assert!(
            theme_css.contains(profile),
            "generated CSS includes House profile {profile}"
        );
    }
    for asset in [
        "css/akibiyori-theme.css",
        "themes/neutral-example/styles.css",
        "themes/forest/styles.css",
        "themes/botanist/styles.css",
        "themes/pacific/styles.css",
        "themes/pacific/fonts/red-hat-display-normal-300-900.ttf",
        "themes/pacific/notices/red-hat-display-OFL.txt",
    ] {
        assert!(
            all_families_source.join(asset).is_file(),
            "all-family source includes {asset}"
        );
    }
    assert_emitted_notices_equal_source(&all_families_source, &package_source);

    let (showcase_manifest, showcase_docs_config, showcase_docs_index) =
        make_packaged_showcase(&package_source, &external);
    let showcase_docs_config_bytes =
        fs::read(&showcase_docs_config).expect("preserve external Docs configuration");
    let showcase_library_output = external.join("target/showcase-library-build");

    let library_consumer = run_root.join("library-consumer");
    fs::create_dir_all(library_consumer.join("src")).unwrap();
    let package_path = package_source
        .display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    fs::write(
        library_consumer.join("Cargo.toml"),
        format!(
            "[package]\nname = \"packaged-library-consumer\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[[bin]]\nname = \"packaged-library-consumer\"\npath = \"src/main.rs\"\n\n[[bin]]\nname = \"packaged-preview-consumer\"\npath = \"src/preview.rs\"\n\n[dependencies]\nakibiyori = {{ path = \"{package_path}\", features = [\"live-preview\"] }}\n"
        ),
    )
    .unwrap();
    fs::write(
        library_consumer.join("src/main.rs"),
        "use std::path::Path;\nfn main() { let report = akibiyori::generate(Path::new(std::env::args().nth(1).as_deref().unwrap()), Path::new(std::env::args().nth(2).as_deref().unwrap()), \"\").unwrap(); assert_eq!(report.authored_pages, 3); assert_eq!(report.operation_pages, 1); assert_eq!(report.model_pages, 1); println!(\"{} {} {}\", report.authored_pages, report.operation_pages, report.model_pages); }\n",
    )
    .unwrap();
    fs::copy(
        manifest_dir.join("tests/fixtures/packaged_preview.rs"),
        library_consumer.join("src/preview.rs"),
    )
    .expect("copy the public API preview consumer into its external crate");
    let library_manifest = library_consumer.join("Cargo.toml");
    let mut library_manifest_text =
        fs::read_to_string(&library_manifest).expect("read external consumer manifest");
    library_manifest_text = library_manifest_text.replace(
        "[dependencies]",
        "[[bin]]\nname = \"packaged-showcase-consumer\"\npath = \"src/showcase.rs\"\n\n[dependencies]",
    );
    fs::write(&library_manifest, library_manifest_text).expect("enable showcase consumer bin");
    fs::copy(
        manifest_dir.join("tests/fixtures/packaged_showcase.rs"),
        library_consumer.join("src/showcase.rs"),
    )
    .expect("copy the external ShowcaseBuildOptions consumer");
    checked(
        Command::new(cargo())
            .args(["generate-lockfile", "--offline"])
            .current_dir(&library_consumer)
            .env(
                "CARGO_TARGET_DIR",
                artifact_namespace.join("library-consumer"),
            )
            .output()
            .expect("generate real external library lockfile"),
        "cargo generate-lockfile --offline for library consumer",
    );
    let library_output = library_consumer.join("target/generated-source");
    let mut library_run = Command::new(cargo());
    library_run
        .args([
            "run",
            "--locked",
            "--offline",
            "--bin",
            "packaged-library-consumer",
            "--",
        ])
        .arg(site_source.join("config.json"))
        .arg(&library_output)
        .current_dir(&library_consumer)
        .env(
            "CARGO_TARGET_DIR",
            artifact_namespace.join("library-consumer"),
        );
    let library_result = checked(
        library_run
            .output()
            .expect("run external Rust library consumer"),
        "external Rust library consumer",
    );
    assert_eq!(
        String::from_utf8_lossy(&library_result.stdout).trim(),
        "3 1 1"
    );
    assert_emitted_notices_equal_source(&library_output, &package_source);
    assert!(
        library_output
            .join("pages/2f7265666572656e63652f.md")
            .is_file()
    );
    assert!(library_consumer.join("Cargo.lock").is_file());
    let (library_source_files, library_source_bytes) = inventory(&library_output);
    assert!(library_source_files >= 20);

    let showcase_build = checked(
        Command::new(cargo())
            .args([
                "run",
                "--locked",
                "--offline",
                "--bin",
                "packaged-showcase-consumer",
                "--",
            ])
            .arg(&showcase_manifest)
            .arg(&showcase_library_output)
            .current_dir(&library_consumer)
            .env(
                "CARGO_TARGET_DIR",
                artifact_namespace.join("library-consumer"),
            )
            .output()
            .expect("run actual external showcase library consumer"),
        "external ShowcaseBuildOptions consumer",
    );
    assert_eq!(
        String::from_utf8_lossy(&showcase_build.stdout).trim(),
        showcase_library_output.join("site").to_string_lossy()
    );
    assert!(
        showcase_library_output
            .join("site/api/reference/index.html")
            .is_file(),
        "external library build composes the first Demo owner"
    );
    assert!(
        showcase_library_output
            .join("site/manual/docs/index.html")
            .is_file(),
        "external library build composes the second Docs owner"
    );

    let preview_target = artifact_namespace.join("library-consumer");
    let preview_build = Command::new(cargo())
        .args([
            "build",
            "--locked",
            "--offline",
            "--bin",
            "packaged-preview-consumer",
            "--message-format=json-render-diagnostics",
        ])
        .current_dir(&library_consumer)
        .env("CARGO_TARGET_DIR", &preview_target)
        .output()
        .expect("build external library preview consumer");
    let preview_build = checked(
        preview_build,
        "build external packaged-library preview consumer",
    );
    let preview_binary = String::from_utf8_lossy(&preview_build.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|message| {
            (message["reason"] == "compiler-artifact"
                && message["target"]["name"] == "packaged-preview-consumer")
                .then(|| message["executable"].as_str().map(PathBuf::from))
                .flatten()
        })
        .expect("resolve external preview executable from Cargo compiler-artifact JSON");

    let external_preview_consumer = run_root.join("external-preview-consumer");
    fs::create_dir_all(external_preview_consumer.join("src"))
        .expect("create live-preview-only consumer");
    fs::write(
        external_preview_consumer.join("Cargo.toml"),
        format!(
            "[package]\nname = \"packaged-external-preview-consumer\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nakibiyori = {{ path = \"{package_path}\", default-features = false, features = [\"live-preview\"] }}\n"
        ),
    )
    .expect("write live-preview-only consumer manifest");
    fs::copy(
        manifest_dir.join("tests/fixtures/packaged_preview.rs"),
        external_preview_consumer.join("src/main.rs"),
    )
    .expect("copy live-preview-only consumer source");
    checked(
        Command::new(cargo())
            .args(["generate-lockfile", "--offline"])
            .current_dir(&external_preview_consumer)
            .env(
                "CARGO_TARGET_DIR",
                artifact_namespace.join("live-preview-only-consumer"),
            )
            .output()
            .expect("generate live-preview-only consumer lockfile"),
        "cargo generate-lockfile for live-preview-only consumer",
    );
    let external_preview_build = Command::new(cargo())
        .args([
            "build",
            "--locked",
            "--offline",
            "--message-format=json-render-diagnostics",
        ])
        .current_dir(&external_preview_consumer)
        .env(
            "CARGO_TARGET_DIR",
            artifact_namespace.join("live-preview-only-consumer"),
        )
        .output()
        .expect("build live-preview-only consumer");
    let external_preview_build = checked(
        external_preview_build,
        "build live-preview-only packaged preview consumer",
    );
    let external_preview_binary = String::from_utf8_lossy(&external_preview_build.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|message| {
            (message["reason"] == "compiler-artifact"
                && message["target"]["name"] == "packaged-external-preview-consumer")
                .then(|| message["executable"].as_str().map(PathBuf::from))
                .flatten()
        })
        .expect("resolve live-preview-only binary from Cargo artifact JSON");

    let moved_source = extract_root.join(format!("{package_stem}-unavailable"));
    fs::rename(&package_source, &moved_source)
        .expect("move only test-owned extracted package tree");
    let showcase_preview_output = external.join("target/installed-showcase-preview");
    let mut showcase_command = Command::new("akibiyori");
    showcase_command
        .args(["serve-showcase", "--manifest"])
        .arg(&showcase_manifest)
        .args(["--output"])
        .arg(&showcase_preview_output)
        .args([
            "--base-path",
            "/package-showcase",
            "--showcase-expected-sites",
            "demo,docs",
            "--host",
            "127.0.0.1",
            "--port",
            "0",
        ])
        .env("PATH", &cli_path)
        .env_remove("AKIBIYORI_COBALT")
        .env_remove("AKIBIYORI_PAGEFIND")
        .env_remove("COBALT")
        .env_remove("PAGEFIND")
        .env_remove("PAGEFIND_UNSTABLE_INDEX_CHUNK_SIZE")
        .current_dir(&external);
    let showcase_preview = InstalledPreview::start(showcase_command);
    let showcase_url = showcase_preview.ready_url();
    assert!(
        showcase_url.ends_with("/package-showcase/manual/docs/"),
        "installed showcase Ready uses the non-first Docs owner route: {showcase_url}"
    );
    let docs_path = "/package-showcase/manual/docs/";
    let (docs_headers, docs_body) = installed_http_get(&showcase_url, docs_path);
    assert!(docs_headers.starts_with("HTTP/1.1 200"), "{docs_headers}");
    assert!(String::from_utf8_lossy(&docs_body).contains("External Manual"));
    let (demo_headers, demo_body) =
        installed_http_get(&showcase_url, "/package-showcase/api/reference/");
    assert!(demo_headers.starts_with("HTTP/1.1 200"), "{demo_headers}");
    assert!(String::from_utf8_lossy(&demo_body).contains("Weather"));
    let (icon_headers, icon_body) =
        installed_http_get(&showcase_url, "/package-showcase/manual/icons/brand.png");
    assert!(icon_headers.starts_with("HTTP/1.1 200"), "{icon_headers}");
    assert!(icon_body.starts_with(b"\x89PNG\r\n\x1a\n"));
    let (search_headers, search_body) = installed_http_get(
        &showcase_url,
        "/package-showcase/manual/pagefind/pagefind-entry.json",
    );
    assert!(
        search_headers.starts_with("HTTP/1.1 200"),
        "{search_headers}"
    );
    assert!(
        !search_body.is_empty(),
        "composed Docs search index is served"
    );

    fs::write(
        &showcase_docs_index,
        "# External Manual\n\nInitial delivered-preview marker.\n",
    )
    .expect("edit authored Docs page in external showcase");
    let (initial_rebuild, edited_headers) = showcase_preview.wait_rebuilt_body(
        &showcase_url,
        docs_path,
        "Initial delivered-preview marker",
        std::time::Instant::now() + Duration::from_secs(120),
    );
    assert!(
        edited_headers.starts_with("HTTP/1.1 200"),
        "{edited_headers}"
    );

    fs::write(&showcase_docs_config, b"{ invalid authored configuration")
        .expect("write invalid real member configuration");
    let build_failed = showcase_preview.wait_stderr_contains("preview build failed:");
    assert!(
        build_failed.contains("config.json") || build_failed.contains("JSON"),
        "processed configuration failure identifies the authored input: {build_failed}"
    );
    let (last_good_headers, last_good_body) = installed_http_get(&showcase_url, docs_path);
    assert!(
        last_good_headers.starts_with("HTTP/1.1 200"),
        "{last_good_headers}"
    );
    assert!(String::from_utf8_lossy(&last_good_body).contains("Initial delivered-preview marker"));

    fs::write(&showcase_docs_config, &showcase_docs_config_bytes)
        .expect("repair external Docs configuration");
    fs::write(
        &showcase_docs_index,
        "# External Manual\n\nRepaired delivered-preview marker.\n",
    )
    .expect("author repaired Docs page content");
    let (repair_rebuild, repaired_headers) = showcase_preview.wait_rebuilt_body(
        &showcase_url,
        docs_path,
        "Repaired delivered-preview marker",
        std::time::Instant::now() + Duration::from_secs(120),
    );
    assert!(
        repaired_headers.starts_with("HTTP/1.1 200"),
        "{repaired_headers}"
    );
    showcase_preview.stop();

    let feature_cache = artifact_namespace.join("feature-matrix");
    for (name, feature_args) in [
        ("no-default", vec!["--no-default-features"]),
        (
            "bundled-only",
            vec!["--no-default-features", "--features", "bundled-build"],
        ),
        (
            "live-only",
            vec!["--no-default-features", "--features", "live-preview"],
        ),
    ] {
        let output = Command::new(cargo())
            .args([
                "check",
                "--locked",
                "--offline",
                "--all-targets",
                "--manifest-path",
            ])
            .arg(moved_source.join("Cargo.toml"))
            .args(&feature_args)
            .env("CARGO_TARGET_DIR", feature_cache.join(name))
            .current_dir(&external)
            .output()
            .unwrap_or_else(|error| panic!("check packaged {name} feature surface: {error}"));
        checked(output, &format!("packaged {name} feature check"));
    }
    let no_default_tests = Command::new(cargo())
        .args([
            "test",
            "--locked",
            "--offline",
            "--lib",
            "--no-default-features",
            "--manifest-path",
        ])
        .arg(moved_source.join("Cargo.toml"))
        .env(
            "CARGO_TARGET_DIR",
            feature_cache.join("no-default-lib-tests"),
        )
        .current_dir(&external)
        .output()
        .expect("run no-default library tests from extracted package");
    let no_default_tests = checked(no_default_tests, "packaged no-default library tests");
    let no_default_test_summary = String::from_utf8_lossy(&no_default_tests.stdout)
        .lines()
        .rfind(|line| line.starts_with("test result:"))
        .unwrap_or("test result output was not emitted")
        .to_owned();

    let mut library_previews = Vec::new();
    let empty_tool_path = external.join("empty-native-tool-path");
    fs::create_dir_all(&empty_tool_path).expect("create owned empty native-tool PATH");
    assert!(!empty_tool_path.join("cobalt").exists());
    assert!(!empty_tool_path.join("pagefind").exists());
    for (name, base_path, route) in [
        ("root", "", "/"),
        ("prefix", "/package-prefix", "/package-prefix/"),
    ] {
        let preview_output = external
            .join("target")
            .join(format!("library-preview-{name}"));
        let mut command = Command::new(&preview_binary);
        command
            .arg(site_source.join("config.json"))
            .arg(&preview_output)
            .arg(base_path)
            .env("PATH", &empty_tool_path)
            .env_remove("AKIBIYORI_COBALT")
            .env_remove("AKIBIYORI_PAGEFIND")
            .env_remove("COBALT")
            .env_remove("PAGEFIND")
            .env_remove("PAGEFIND_UNSTABLE_INDEX_CHUNK_SIZE")
            .current_dir(&external);
        let preview = LibraryPreview::start(command);
        let url = preview.ready_url();
        assert!(url.ends_with(route), "library preview Ready URL: {url}");
        let (headers, body) = installed_http_get(&url, route);
        assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
        assert!(String::from_utf8_lossy(&body).contains("Weather"));
        let mut slash_discriminators = Vec::new();
        for suffix in ["//reference", "/%2freference"] {
            let path = format!("{base_path}{suffix}");
            let (bad_headers, bad_body) = installed_http_get(&url, &path);
            assert!(
                bad_headers.starts_with("HTTP/1.1 400"),
                "{path}: {bad_headers}"
            );
            assert!(!bad_headers.to_ascii_lowercase().contains("location:"));
            assert_eq!(bad_body, b"bad request");
            slash_discriminators.push(json!({"path": path, "status": 400}));
        }
        if !base_path.is_empty() {
            let (outside_headers, _) = installed_http_get(&url, "/%2freference");
            assert!(
                outside_headers.starts_with("HTTP/1.1 404"),
                "{outside_headers}"
            );
        }
        let page = site_source.join("content/index.md");
        let original = fs::read(&page).expect("read public starter page");
        let marker = format!("\n\n## External library preview edit {name}\n");
        let mut changed = original.clone();
        changed.extend_from_slice(marker.as_bytes());
        fs::write(&page, changed).expect("write live library-consumer input change");
        let rebuilt = preview.wait_line("REBUILT");
        assert!(rebuilt.starts_with("REBUILT"));
        let (rebuilt_headers, rebuilt_body) = installed_http_get(&url, route);
        assert!(
            rebuilt_headers.starts_with("HTTP/1.1 200"),
            "{rebuilt_headers}"
        );
        assert!(
            String::from_utf8_lossy(&rebuilt_body)
                .contains(&format!("External library preview edit {name}"))
        );
        fs::write(&page, original).expect("restore public starter input");
        preview.wait_line("REBUILT");
        preview.stop();
        library_previews.push(json!({
            "kind": name,
            "url": url,
            "output": preview_output,
            "binary": preview_binary.clone(),
            "binary_sha256": sha256(&preview_binary),
            "outside_checkout": true,
            "outside_extracted_package_at_execution": true,
            "native_tools_on_path": false,
            "native_tool_path": empty_tool_path,
            "slash_discriminators": slash_discriminators,
            "watched_edit_rebuilt": true,
            "public_control_cancel_joined": true,
        }));
    }
    let mut external_previews = Vec::new();
    for (name, base_path, route) in [
        ("root", "", "/"),
        ("prefix", "/external-prefix", "/external-prefix/"),
    ] {
        let preview_output = external
            .join("target")
            .join(format!("external-live-preview-{name}"));
        let mut command = Command::new(&external_preview_binary);
        command
            .arg(site_source.join("config.json"))
            .arg(&preview_output)
            .arg(base_path)
            .env("PATH", &empty_tool_path)
            .env("AKIBIYORI_COBALT", &cobalt_resolved)
            .env("AKIBIYORI_PAGEFIND", &pagefind_resolved)
            .env_remove("COBALT")
            .env_remove("PAGEFIND")
            .env_remove("PAGEFIND_UNSTABLE_INDEX_CHUNK_SIZE")
            .current_dir(&external);
        let preview = LibraryPreview::start(command);
        let url = preview.ready_url();
        assert!(url.ends_with(route), "external-engine Ready URL: {url}");
        let (headers, body) = installed_http_get(&url, route);
        assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
        assert!(String::from_utf8_lossy(&body).contains("Weather"));
        let mut slash_discriminators = Vec::new();
        for suffix in ["//reference", "/%2freference"] {
            let path = format!("{base_path}{suffix}");
            let (bad_headers, bad_body) = installed_http_get(&url, &path);
            assert!(
                bad_headers.starts_with("HTTP/1.1 400"),
                "{path}: {bad_headers}"
            );
            assert!(!bad_headers.to_ascii_lowercase().contains("location:"));
            assert_eq!(bad_body, b"bad request");
            slash_discriminators.push(json!({"path": path, "status": 400}));
        }
        if !base_path.is_empty() {
            let (outside_headers, _) = installed_http_get(&url, "/%2freference");
            assert!(
                outside_headers.starts_with("HTTP/1.1 404"),
                "{outside_headers}"
            );
        }
        preview.stop();
        external_previews.push(json!({
            "kind": name,
            "url": url,
            "output": preview_output,
            "feature_set": "default-features=false, live-preview",
            "binary": external_preview_binary.clone(),
            "binary_sha256": sha256(&external_preview_binary),
            "cobalt": cobalt_resolved,
            "cobalt_version": cobalt_version,
            "cobalt_sha256": sha256(&cobalt_resolved),
            "pagefind": pagefind_resolved,
            "pagefind_version": pagefind_version,
            "pagefind_sha256": sha256(&pagefind_resolved),
            "native_tool_path": empty_tool_path,
            "slash_discriminators": slash_discriminators,
            "public_control_cancel_joined": true,
        }));
    }
    let independence_output = external.join("target/after-extracted-source-moved");
    let mut independent_build = Command::new("akibiyori");
    independent_build
        .args(["build", "--config"])
        .arg(site_source.join("config.json"))
        .args(["--output"])
        .arg(&independence_output)
        .env("PATH", &cli_path)
        .env_remove("PAGEFIND_UNSTABLE_INDEX_CHUNK_SIZE")
        .current_dir(&external);
    checked(
        independent_build
            .output()
            .expect("run installed CLI after extracted source moved"),
        "installed CLI after extracted source moved",
    );
    assert_emitted_notices_equal_source(&independence_output.join("source"), &moved_source);
    stage_starter_assets(&site_source, &independence_output.join("site"));
    assert_emitted_notices_equal_source(&independence_output.join("site"), &moved_source);
    assert!(independence_output.join("site/index.html").is_file());

    let mut receipt =
        fs::File::create(run_root.join("receipt.json")).expect("create package consumer receipt");
    writeln!(
        receipt,
        "{}",
        serde_json::to_string_pretty(&json!({
            "archive": archive,
            "frozen_archive": candidate_archive,
            "archive_sha256": sha256(&archive),
            "archive_compressed_bytes": archive_size,
            "package_size_limit_compressed_bytes": 10_000_000,
            "archive_file_count": members.lines().count(),
            "archive_unpacked_file_count_and_bytes": package_inventory,
            "retained_notice_paths": retained_notices,
            "installed_binary": command_resolved,
            "installed_binary_sha256": sha256(&installed_bin),
            "version": String::from_utf8_lossy(&version.stdout).trim(),
            "build_engines": {
                "selection": "bundled Rust libraries",
                "cobalt_bin_crate_version": "0.20.4",
                "cobalt_config_crate_version": "0.19.9",
                "pagefind_crate_version": "1.5.2",
                "external_tool_executables_on_runtime_PATH": false,
            },
            "explicit_external_engines": {
                "cobalt": {
                    "path": cobalt_resolved,
                    "version": cobalt_version,
                    "sha256": sha256(&cobalt_resolved),
                },
                "pagefind": {
                    "path": pagefind_resolved,
                    "version": pagefind_version,
                    "sha256": sha256(&pagefind_resolved),
                },
                "served_prefix": explicit_served,
            },
            "run_root": run_root,
            "external_consumer": external,
            "external_consumer_outside_checkout": !external_real.starts_with(&checkout_real),
            "external_consumer_outside_extracted_package": !external_real.starts_with(&package_source_real),
            "external_library_preview": library_previews,
            "external_engine_live_preview": external_previews,
            "external_showcase": {
                "manifest": showcase_manifest,
                "manifest_sha256": sha256(&showcase_manifest),
                "library_build_output": showcase_library_output,
                "installed_preview_output": showcase_preview_output,
                "docs_config": showcase_docs_config,
                "docs_config_sha256": sha256(&showcase_docs_config),
                "docs_entry_route": "/manual/docs/",
                "base_path": "/package-showcase",
                "ready_url": showcase_url,
                "requested_routes": [
                    "/package-showcase/manual/docs/",
                    "/package-showcase/api/reference/",
                    "/package-showcase/manual/icons/brand.png",
                    "/package-showcase/manual/pagefind/pagefind-entry.json"
                ],
                "owners_in_manifest_order": [
                    {"id": "demo", "mount": "/api"},
                    {"id": "docs", "mount": "/manual"}
                ],
                "invalid_config_failure_line": build_failed,
                "initial_edit_rebuild_event": initial_rebuild,
                "repair_rebuild_event": repair_rebuild,
                "real_pagefind_index_served": true,
                "processed_build_failed_before_last_good_check": true,
                "repaired_authored_content_served": true,
                "interrupt_exit_and_reap": true,
            },
            "feature_matrix": {
                "archive_sha256": archive_sha256,
                "target_root": feature_cache,
                "nondefault_all_target_checks": ["no-default", "bundled-only", "live-only"],
                "no_default_library_tests": no_default_test_summary,
            },
            "build_inventories": build_inventories,
            "all_families_source": all_families_source,
            "all_families_source_inventory": inventory(&all_families_source),
            "all_families_source_sha256": tree_hashes(&all_families_source),
            "library_consumer": library_consumer,
            "library_generated_source": library_output,
            "library_generated_source_file_count": library_source_files,
            "library_generated_source_bytes": library_source_bytes,
            "library_generated_source_sha256": tree_hashes(&library_output),
            "source_independence_output": independence_output,
            "installed_previews": installed_previews,
            "archive_sha256": archive_sha256,
            "artifact_namespace": artifact_namespace,
        }))
        .expect("serialize receipt")
    )
    .unwrap();
    println!(
        "packaged-consumer-receipt: {}",
        run_root.join("receipt.json").display()
    );
}
