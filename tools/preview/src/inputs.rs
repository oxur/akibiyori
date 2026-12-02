use std::collections::BTreeSet;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Fingerprint {
    pub(crate) digest: u64,
    pub(crate) errors: Vec<String>,
}

pub(crate) fn compiled(repo: &Path) -> Fingerprint {
    let mut paths = BTreeSet::new();
    let mut errors = Vec::new();
    for root in [repo.join("src"), repo.join("theme")] {
        collect_tree(&root, &mut paths, &mut errors);
    }
    for relative in [
        "Cargo.toml",
        "Cargo.lock",
        "build.rs",
        "LICENSE",
        "THIRD_PARTY_NOTICES.md",
        "examples/kubernetes/upstream/LICENSE",
        "examples/petstore/LICENSE",
        "examples/observatory/themes/neutral-example/theme.json",
        "examples/observatory/themes/neutral-example/overrides.css",
    ] {
        let path = repo.join(relative);
        if path.exists() {
            paths.insert(path.clone());
        }
    }
    fingerprint(paths, errors)
}

pub(crate) fn runtime(repo: &Path, selected: Option<&Path>) -> Fingerprint {
    let mut paths = BTreeSet::new();
    let mut errors = Vec::new();
    for relative in [
        "docs",
        "examples/observatory",
        "examples/kubernetes",
        "examples/petstore",
        "examples/fumadocs-reference",
    ] {
        let path = repo.join(relative);
        if path.is_dir() {
            collect_tree(&path, &mut paths, &mut errors);
        } else if path.exists() {
            paths.insert(path.clone());
        }
    }
    match std::fs::read_dir(repo.join("examples")) {
        Ok(entries) => {
            for entry in entries {
                match entry {
                    Ok(entry) => {
                        let path = entry.path();
                        let is_regular_json =
                            std::fs::symlink_metadata(&path).is_ok_and(|metadata| {
                                metadata.is_file() && !metadata.file_type().is_symlink()
                            });
                        if path
                            .extension()
                            .is_some_and(|extension| extension == "json")
                            && is_regular_json
                        {
                            paths.insert(path);
                        }
                    }
                    Err(error) => {
                        errors.push(format!("{}: {error}", repo.join("examples").display()))
                    }
                }
            }
        }
        Err(error) => errors.push(format!("{}: {error}", repo.join("examples").display())),
    }
    if let Some(path) = selected {
        paths.insert(path.to_owned());
    }
    fingerprint(paths, errors)
}

fn collect_tree(root: &Path, paths: &mut BTreeSet<PathBuf>, errors: &mut Vec<String>) {
    let dir_entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) => {
            paths.insert(root.to_owned());
            errors.push(format!("{}: {error}", root.display()));
            return;
        }
    };
    paths.insert(root.to_owned());
    let mut entries = Vec::new();
    for result in dir_entries {
        match result {
            Ok(entry) => entries.push(entry),
            Err(error) => errors.push(format!("{}: {error}", root.display())),
        }
    }
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        if entry.file_name() == ".git" || entry.file_name() == "target" {
            continue;
        }
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(error) => {
                paths.insert(path.clone());
                errors.push(format!("{}: {error}", path.display()));
                continue;
            }
        };
        if kind.is_dir() {
            collect_tree(&path, paths, errors);
        } else if kind.is_file() {
            paths.insert(path);
        } else {
            // Symlinks and special files affect directory membership but are
            // never opened as part of a source fingerprint.
            paths.insert(path.clone());
            if kind.is_symlink() {
                errors.push(format!(
                    "{}: symlinks are excluded from source fingerprints",
                    path.display()
                ));
            } else {
                errors.push(format!(
                    "{}: special files are excluded from source fingerprints",
                    path.display()
                ));
            }
        }
    }
}

fn fingerprint(paths: BTreeSet<PathBuf>, mut errors: Vec<String>) -> Fingerprint {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for path in paths {
        path.hash(&mut hasher);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_file() => match std::fs::read(&path) {
                Ok(contents) => contents.hash(&mut hasher),
                Err(error) => {
                    let message = format!("{}: {error}", path.display());
                    message.hash(&mut hasher);
                    errors.push(message);
                }
            },
            Ok(metadata) => {
                metadata.file_type().is_dir().hash(&mut hasher);
                metadata.file_type().is_symlink().hash(&mut hasher);
                if metadata.file_type().is_symlink() {
                    errors.push(format!(
                        "{}: symlinks are excluded from source fingerprints",
                        path.display()
                    ));
                }
            }
            Err(error) => {
                let message = format!("{}: {error}", path.display());
                message.hash(&mut hasher);
                errors.push(message);
            }
        }
    }
    errors.sort();
    Fingerprint {
        digest: hasher.finish(),
        errors,
    }
}
