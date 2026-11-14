//! Adapters for the pinned Cobalt and Pagefind library APIs.

use std::path::{Component, Path, PathBuf};

use crate::Error;

/// Build generated Cobalt source with the pinned in-process Cobalt API.
pub(crate) fn build_cobalt(config_path: &Path, served_dir: &Path) -> Result<(), Error> {
    let mut raw_config = cobalt_config::Config::from_file(config_path)
        .map_err(|error| bundled_error("load Cobalt configuration", format!("{error:#}")))?;
    raw_config.abs_dest = Some(served_dir.to_path_buf());

    let config = cobalt::Config::from_config(raw_config)
        .map_err(|error| bundled_error("configure Cobalt", format!("{error:#}")))?;
    cobalt::build(config).map_err(|error| bundled_error("Cobalt build", format!("{error:#}")))
}

/// Run the Pagefind async API in its own thread and write its synthetic files.
pub(crate) fn build_pagefind(served_dir_text: String, pagefind_root: &Path) -> Result<(), Error> {
    let pagefind_root = pagefind_root.to_path_buf();
    let worker = std::thread::Builder::new()
        .name("akibiyori-pagefind".to_owned())
        .spawn(move || pagefind_worker(&served_dir_text, &pagefind_root))
        .map_err(|error| bundled_error("start Pagefind worker", error.to_string()))?;

    worker.join().map_err(|panic| {
        bundled_error(
            "join Pagefind worker",
            panic
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| {
                    panic
                        .downcast_ref::<&'static str>()
                        .map(|s| (*s).to_owned())
                })
                .unwrap_or_else(|| "worker panicked with a non-string payload".to_owned()),
        )
    })?
}

fn pagefind_worker(served_dir_text: &str, pagefind_root: &Path) -> Result<(), Error> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| bundled_error("create Pagefind runtime", error.to_string()))?;

    let files = runtime.block_on(async {
        let mut index = pagefind::api::PagefindIndex::new(None)
            .map_err(|error| bundled_error("initialize Pagefind", format!("{error:#}")))?;
        index
            .add_directory(served_dir_text.to_owned(), None)
            .await
            .map_err(|error| {
                bundled_error("index served pages with Pagefind", format!("{error:#}"))
            })?;
        index
            .get_files()
            .await
            .map_err(|error| bundled_error("generate Pagefind files", format!("{error:#}")))
    })?;

    for file in files {
        let relative_path = safe_pagefind_path(&file.filename)?;
        let destination = pagefind_root.join(&relative_path);
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).map_err(|error| Error::write(parent, error))?;
        }
        std::fs::write(&destination, file.contents)
            .map_err(|error| Error::write(&destination, error))?;
    }
    Ok(())
}

fn is_safe_relative_path(path: &Path) -> bool {
    !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

fn bundled_error(stage: &'static str, message: impl Into<String>) -> Error {
    Error::BundledBuild {
        stage,
        message: message.into(),
    }
}

/// Validate the UTF-8 path required by Pagefind's string-based API.
pub(crate) fn pagefind_path(path: &Path) -> Result<String, Error> {
    path.to_str().map(str::to_owned).ok_or_else(|| {
        bundled_error(
            "prepare Pagefind input",
            format!(
                "served directory path is not valid UTF-8: {}",
                path.display()
            ),
        )
    })
}

/// Validate the path components returned by Pagefind before joining them to its output root.
pub(crate) fn safe_pagefind_path(path: &Path) -> Result<PathBuf, Error> {
    if is_safe_relative_path(path) {
        Ok(path.to_path_buf())
    } else {
        Err(bundled_error(
            "write Pagefind files",
            format!(
                "Pagefind returned an unsafe output path: {}",
                path.display()
            ),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::safe_pagefind_path;

    #[test]
    fn pagefind_output_paths_reject_absolute_and_parent_components() {
        for unsafe_path in [
            Path::new("/tmp/escaped"),
            Path::new("../escaped"),
            Path::new("a/../../escaped"),
        ] {
            assert!(
                safe_pagefind_path(unsafe_path).is_err(),
                "reject {}",
                unsafe_path.display()
            );
        }
        assert_eq!(
            safe_pagefind_path(Path::new("wasm/en.pagefind")).unwrap(),
            Path::new("wasm/en.pagefind")
        );
    }
}
