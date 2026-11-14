#![cfg(feature = "bundled-build")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use akibiyori::{BuildOptions, build};
use tempfile::TempDir;

fn repository_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn example_config() -> PathBuf {
    repository_root().join("examples/observatory/config.json")
}

fn native_program(name: &str, fallback: &str) -> PathBuf {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from(fallback), PathBuf::from)
}

fn run_default_cli(
    config: &Path,
    output: &Path,
    prefix: &str,
    current_dir: &Path,
    path: &Path,
    pass_empty_flags: bool,
) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_akibiyori"));
    command
        .current_dir(current_dir)
        .env("PATH", path)
        .env("PAGEFIND_OUTPUT_SUBDIR", "must-be-ignored")
        .env_remove("PAGEFIND_UNSTABLE_INDEX_CHUNK_SIZE")
        .args([
            "build",
            "--config",
            config.to_str().expect("test config path is UTF-8"),
            "--output",
            output.to_str().expect("test output path is UTF-8"),
        ]);
    if !prefix.is_empty() {
        command.args(["--base-path", prefix]);
    }
    if pass_empty_flags {
        command.args(["--cobalt", "", "--pagefind", ""]);
    }
    command.output().expect("run the real Akibiyori CLI")
}

#[test]
fn default_cli_builds_root_and_prefix_without_native_tools_on_path() {
    let temp = TempDir::new().expect("temporary build root");
    let empty_path = temp.path().join("empty-path");
    let caller = temp.path().join("caller");
    fs::create_dir_all(&empty_path).expect("empty PATH directory");
    fs::create_dir_all(&caller).expect("caller working directory");

    // The library API must bypass Pagefind's documented CLI config and ordinary
    // option layers. A valid bundled build stays rooted in the default bundle.
    fs::write(
        caller.join("pagefind.yml"),
        "this is not valid pagefind config",
    )
    .unwrap();

    for (name, prefix) in [("root", ""), ("prefix", "/akibiyori-test")] {
        let output = temp.path().join(name);
        let result = run_default_cli(
            &example_config(),
            &output,
            prefix,
            &caller,
            &empty_path,
            false,
        );
        assert!(
            result.status.success(),
            "default bundled CLI build failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );

        let served = if prefix.is_empty() {
            output.join("site")
        } else {
            output.join("site/akibiyori-test")
        };
        assert!(served.join("index.html").is_file(), "Cobalt HTML exists");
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
        assert!(!served.join("must-be-ignored").exists());
    }

    let empty_flags_output = temp.path().join("explicit-empty-flags");
    let empty_flags = run_default_cli(
        &example_config(),
        &empty_flags_output,
        "",
        &caller,
        &empty_path,
        true,
    );
    assert!(
        empty_flags.status.success(),
        "explicit empty executable flags select bundled engines: {}",
        String::from_utf8_lossy(&empty_flags.stderr)
    );
    assert!(
        empty_flags_output
            .join("site/pagefind/pagefind-entry.json")
            .is_file()
    );
}

#[test]
fn sync_build_is_safe_inside_an_existing_tokio_runtime() {
    let temp = TempDir::new().expect("temporary build root");
    let options = BuildOptions::new(example_config(), temp.path().join("async-caller"));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("caller Tokio runtime");

    let report = runtime
        .block_on(async { build(&options) })
        .expect("sync build from an active Tokio runtime");
    assert!(report.served_dir.join("index.html").is_file());
    assert!(
        report
            .served_dir
            .join("pagefind/pagefind-entry.json")
            .is_file()
    );
}

#[test]
fn either_external_override_can_mix_with_the_other_bundled_engine() {
    let temp = TempDir::new().expect("temporary build root");

    let mut external_cobalt =
        BuildOptions::new(example_config(), temp.path().join("external-cobalt"));
    external_cobalt.cobalt = native_program("COBALT", "cobalt");
    let cobalt_report =
        build(&external_cobalt).expect("real external Cobalt plus bundled Pagefind");
    assert!(
        cobalt_report
            .served_dir
            .join("pagefind/pagefind-entry.json")
            .is_file()
    );

    let mut external_pagefind =
        BuildOptions::new(example_config(), temp.path().join("external-pagefind"));
    external_pagefind.pagefind = native_program("PAGEFIND", "pagefind");
    let pagefind_report =
        build(&external_pagefind).expect("bundled Cobalt plus real external Pagefind");
    assert!(
        pagefind_report
            .served_dir
            .join("pagefind/pagefind-entry.json")
            .is_file()
    );

    for relative in [
        "index.html",
        "reference/index.html",
        "pagefind/pagefind-entry.json",
    ] {
        assert_eq!(
            fs::read(cobalt_report.served_dir.join(relative)).expect("read mixed build output"),
            fs::read(pagefind_report.served_dir.join(relative)).expect("read bundled build output"),
            "bundled and external engine outputs agree at {relative}"
        );
    }
}

#[cfg(unix)]
#[test]
fn non_utf8_pagefind_path_fails_before_generation_writes() {
    use std::os::unix::ffi::OsStringExt;

    let temp = TempDir::new().expect("temporary build root");
    let output = temp
        .path()
        .join(std::ffi::OsString::from_vec(vec![b'o', 0xff, b'u', b't']));
    let options = BuildOptions::new(example_config(), &output);

    let error = build(&options).expect_err("Pagefind requires a UTF-8 directory string");
    assert!(error.to_string().contains("not valid UTF-8"));
    assert!(!output.exists(), "preflight failure leaves output absent");
}
