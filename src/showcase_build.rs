use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::{check_output, validate_base_path};
use crate::showcase::{LoadedSite, ShowcasePlan};
use crate::{
    BuildOptions, BuildReport, Error, GenerationOptions, ShowcaseOptions, build_with_options,
};

/// Inputs for building every owner in a validated showcase manifest.
#[derive(Debug, Clone)]
pub struct ShowcaseBuildOptions {
    manifest: PathBuf,
    output: PathBuf,
    base_path: String,
    cobalt: PathBuf,
    pagefind: PathBuf,
    generation: GenerationOptions,
}

impl ShowcaseBuildOptions {
    /// Construct whole-showcase build inputs with the default build engines.
    pub fn new(manifest: impl Into<PathBuf>, output: impl Into<PathBuf>) -> Self {
        Self {
            manifest: manifest.into(),
            output: output.into(),
            base_path: String::new(),
            cobalt: PathBuf::new(),
            pagefind: PathBuf::new(),
            generation: GenerationOptions::default(),
        }
    }

    /// Set a normalized URL prefix shared by every showcase member.
    pub fn with_base_path(mut self, base_path: impl Into<String>) -> Self {
        self.base_path = base_path.into();
        self
    }

    /// Select an explicit Cobalt executable or PATH-resolved command name.
    pub fn with_cobalt(mut self, cobalt: impl Into<PathBuf>) -> Self {
        self.cobalt = cobalt.into();
        self
    }

    /// Select an explicit Pagefind executable or PATH-resolved command name.
    pub fn with_pagefind(mut self, pagefind: impl Into<PathBuf>) -> Self {
        self.pagefind = pagefind.into();
        self
    }

    /// Apply the same generation options to every member.
    pub fn with_generation_options(mut self, generation: GenerationOptions) -> Self {
        self.generation = generation;
        self
    }

    #[cfg(feature = "live-preview")]
    pub(crate) fn manifest(&self) -> &Path {
        &self.manifest
    }

    #[cfg(feature = "live-preview")]
    pub(crate) fn output(&self) -> &Path {
        &self.output
    }

    #[cfg(feature = "live-preview")]
    pub(crate) fn base_path(&self) -> &str {
        &self.base_path
    }

    #[cfg(feature = "live-preview")]
    pub(crate) fn generation_options(&self) -> &GenerationOptions {
        &self.generation
    }

    #[cfg(feature = "live-preview")]
    pub(crate) fn with_output(mut self, output: impl Into<PathBuf>) -> Self {
        self.output = output.into();
        self
    }
}

/// Build report for one owner in a composed showcase.
#[derive(Debug, Clone)]
pub struct ShowcaseSiteBuildReport {
    /// Logical site identifier from the manifest.
    pub id: String,
    /// Build output and generation counts for this site.
    pub build: BuildReport,
}

/// Locations and per-owner reports for a completed showcase build.
#[derive(Debug, Clone)]
pub struct ShowcaseBuildReport {
    /// Reports in manifest order, with each site's own source and index paths.
    pub sites: Vec<ShowcaseSiteBuildReport>,
    /// Combined static site root before the optional global URL prefix.
    pub site_root: PathBuf,
    /// Directory that serves the composed site at the requested prefix.
    pub served_dir: PathBuf,
    /// Docs owner's mount and entry route, relative to the global prefix.
    pub entry_route: String,
}

/// Generate, build, index and compose every site in a version-1 showcase manifest.
///
/// Each owner is built with the ordinary site pipeline. The output must be
/// absent or an empty real directory. A member failure can leave its owned
/// intermediate build under `builds/`; the combined `site/` is created only
/// after every member succeeds and the full merge inventory is validated.
///
/// # Errors
/// Returns [`Error`] for invalid manifests, member configurations, engine
/// failures, unsafe output trees, merge collisions, or filesystem failures.
pub fn build_showcase(options: &ShowcaseBuildOptions) -> Result<ShowcaseBuildReport, Error> {
    build_showcase_with_policy(options, None)
}

pub(crate) fn build_showcase_with_policy(
    options: &ShowcaseBuildOptions,
    protected_inputs: Option<&crate::input::ProtectedInputPolicy>,
) -> Result<ShowcaseBuildReport, Error> {
    validate_base_path(&options.base_path)?;
    check_output(&options.output)?;
    if options.generation.showcase_selection().is_some() {
        return Err(Error::Invalid(
            "whole-showcase builds supply each member's showcase context internally".to_owned(),
        ));
    }

    let plan = Arc::new(ShowcasePlan::load(
        &options.manifest,
        options.generation.expected_showcase_sites(),
        protected_inputs.or(options.generation.protected_inputs.as_ref()),
    )?);
    let stage_names = stage_names(plan.members())?;
    let member_base_paths = plan
        .members()
        .iter()
        .map(|site| {
            let base_path = format!("{}{}", options.base_path, site.mount);
            validate_base_path(&base_path)?;
            Ok(base_path)
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let caller_dir = std::env::current_dir().map_err(|source| Error::NativeSpawn {
        program: "current directory".to_owned(),
        stage: "resolve showcase output paths",
        source,
    })?;
    let output_root = absolute_path(&caller_dir, &options.output);

    let mut reports = Vec::with_capacity(plan.members().len());
    let mut trees = Vec::with_capacity(plan.members().len());
    for ((site, stage_name), base_path) in plan
        .members()
        .iter()
        .zip(stage_names)
        .zip(member_base_paths)
    {
        let stage_root = output_root.join("builds").join(stage_name);
        let mut build = BuildOptions::new(&site.config_path, &stage_root);
        build.base_path = base_path;
        build.cobalt = options.cobalt.clone();
        build.pagefind = options.pagefind.clone();
        let selection = ShowcaseOptions {
            manifest: options.manifest.clone(),
            site: site.id.clone(),
        };
        let mut generation = options.generation.clone();
        if let Some(policy) = protected_inputs.or(options.generation.protected_inputs.as_ref()) {
            generation = generation.with_protected_inputs(policy.clone());
        }
        let generation = generation.with_showcase_plan(selection, Arc::clone(&plan));
        let report =
            build_with_options(&build, &generation).map_err(|source| Error::ShowcaseBuild {
                site: site.id.clone(),
                source: Box::new(source),
            })?;
        collect_site_tree(&report.site_root, Path::new(""), &site.id, &mut trees)?;
        reports.push(ShowcaseSiteBuildReport {
            id: site.id.clone(),
            build: report,
        });
    }

    validate_merge_inventory(&trees)?;
    let site_root = output_root.join("site");
    merge_site_trees(&site_root, &trees)?;
    let served_dir = if options.base_path.is_empty() {
        site_root.clone()
    } else {
        site_root.join(options.base_path.trim_start_matches('/'))
    };
    let docs_member = plan.docs_member()?;
    let entry_route = format!("{}{}", docs_member.mount, plan.docs_route());

    Ok(ShowcaseBuildReport {
        sites: reports,
        site_root,
        served_dir,
        entry_route,
    })
}

fn absolute_path(caller_dir: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        caller_dir.join(path)
    }
}

fn stage_names(sites: &[LoadedSite]) -> Result<Vec<String>, Error> {
    let mut names = vec![None; sites.len()];
    let mut used = BTreeSet::new();

    for (index, site) in sites.iter().enumerate() {
        if portable_stage_name(&site.id) {
            let folded = site.id.to_ascii_lowercase();
            if used.insert(folded) {
                names[index] = Some(site.id.clone());
            }
        }
    }

    for (index, _) in sites.iter().enumerate() {
        if names[index].is_some() {
            continue;
        }
        let stem = format!("site-{}", index + 1);
        let mut candidate = stem.clone();
        let mut suffix = 2_u32;
        while !used.insert(candidate.to_ascii_lowercase()) {
            candidate = format!("{stem}-{suffix}");
            suffix = suffix.checked_add(1).ok_or_else(|| {
                Error::Invalid("showcase staging name space is exhausted".to_owned())
            })?;
        }
        names[index] = Some(candidate);
    }

    names
        .into_iter()
        .map(|name| {
            name.ok_or_else(|| Error::Invalid("showcase staging name was not allocated".into()))
        })
        .collect()
}

fn portable_stage_name(value: &str) -> bool {
    if value.is_empty()
        || value.len() > 80
        || value == "."
        || value == ".."
        || value.ends_with('.')
        || value.ends_with(' ')
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return false;
    }
    let stem = value
        .split('.')
        .next()
        .unwrap_or(value)
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return false;
    }
    for prefix in ["COM", "LPT"] {
        if let Some(suffix) = stem.strip_prefix(prefix)
            && suffix.len() == 1
            && matches!(suffix.as_bytes()[0], b'1'..=b'9')
        {
            return false;
        }
    }
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TreeKind {
    Directory,
    File,
}

#[derive(Debug)]
struct TreeEntry {
    owner: String,
    source: PathBuf,
    relative: PathBuf,
    kind: TreeKind,
}

fn collect_site_tree(
    root: &Path,
    relative: &Path,
    owner: &str,
    entries: &mut Vec<TreeEntry>,
) -> Result<(), Error> {
    let metadata = fs::symlink_metadata(root).map_err(|error| Error::read(root, error))?;
    if metadata.file_type().is_symlink() {
        return Err(Error::Invalid(format!(
            "showcase site {owner:?} produced a symlink at {}",
            root.display()
        )));
    }
    if metadata.is_dir() {
        if !relative.as_os_str().is_empty() {
            entries.push(TreeEntry {
                owner: owner.to_owned(),
                source: root.to_path_buf(),
                relative: relative.to_path_buf(),
                kind: TreeKind::Directory,
            });
        }
        let mut children = fs::read_dir(root)
            .map_err(|error| Error::read(root, error))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| Error::read(root, error))?;
        children.sort_by_key(|entry| entry.file_name());
        for child in children {
            let name = child.file_name();
            collect_site_tree(&child.path(), &relative.join(name), owner, entries)?;
        }
    } else if metadata.is_file() {
        entries.push(TreeEntry {
            owner: owner.to_owned(),
            source: root.to_path_buf(),
            relative: relative.to_path_buf(),
            kind: TreeKind::File,
        });
    } else {
        return Err(Error::Invalid(format!(
            "showcase site {owner:?} produced a non-file entry at {}",
            root.display()
        )));
    }
    Ok(())
}

fn validate_merge_inventory(entries: &[TreeEntry]) -> Result<(), Error> {
    let mut exact = BTreeMap::<PathBuf, (TreeKind, &str)>::new();
    let mut folded = BTreeMap::<String, PathBuf>::new();
    let mut files = BTreeSet::<PathBuf>::new();
    let mut directories = BTreeSet::<PathBuf>::new();

    for entry in entries {
        let folded_path = ascii_fold_path(&entry.relative);
        if let Some(previous) = folded.get(&folded_path)
            && previous != &entry.relative
        {
            return Err(Error::Invalid(format!(
                "showcase site {:?} path {} differs only by ASCII case from {}",
                entry.owner,
                entry.relative.display(),
                previous.display()
            )));
        }
        folded.insert(folded_path, entry.relative.clone());

        if entry.kind == TreeKind::File && directories.contains(&entry.relative) {
            return Err(Error::Invalid(format!(
                "showcase site {:?} file/directory collision at {}",
                entry.owner,
                entry.relative.display()
            )));
        }
        if entry.kind == TreeKind::Directory && files.contains(&entry.relative) {
            return Err(Error::Invalid(format!(
                "showcase site {:?} directory/file collision at {}",
                entry.owner,
                entry.relative.display()
            )));
        }
        for ancestor in entry.relative.ancestors().skip(1) {
            if ancestor.as_os_str().is_empty() {
                break;
            }
            if files.contains(ancestor) {
                return Err(Error::Invalid(format!(
                    "showcase site {:?} descends beneath a file at {}",
                    entry.owner,
                    ancestor.display()
                )));
            }
        }

        if let Some((previous_kind, previous_owner)) = exact.get(&entry.relative) {
            if entry.kind != TreeKind::Directory || *previous_kind != TreeKind::Directory {
                return Err(Error::Invalid(format!(
                    "showcase sites {:?} and {:?} both produce {}",
                    previous_owner,
                    entry.owner,
                    entry.relative.display()
                )));
            }
        } else {
            exact.insert(entry.relative.clone(), (entry.kind, &entry.owner));
        }

        match entry.kind {
            TreeKind::Directory => {
                directories.insert(entry.relative.clone());
            }
            TreeKind::File => {
                files.insert(entry.relative.clone());
            }
        }
    }
    Ok(())
}

fn ascii_fold_path(path: &Path) -> String {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join("/")
}

fn merge_site_trees(output: &Path, entries: &[TreeEntry]) -> Result<(), Error> {
    for entry in entries
        .iter()
        .filter(|entry| entry.kind == TreeKind::Directory)
    {
        fs::create_dir_all(output.join(&entry.relative))
            .map_err(|error| Error::write(output.join(&entry.relative), error))?;
    }
    for entry in entries.iter().filter(|entry| entry.kind == TreeKind::File) {
        let destination = output.join(&entry.relative);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|error| Error::write(parent, error))?;
        }
        let metadata =
            fs::metadata(&entry.source).map_err(|error| Error::read(&entry.source, error))?;
        let mut source =
            File::open(&entry.source).map_err(|error| Error::read(&entry.source, error))?;
        let mut target = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&destination)
            .map_err(|error| Error::write(&destination, error))?;
        io::copy(&mut source, &mut target).map_err(|error| Error::write(&destination, error))?;
        fs::set_permissions(&destination, metadata.permissions())
            .map_err(|error| Error::write(&destination, error))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{TreeEntry, TreeKind, validate_merge_inventory};
    use std::path::PathBuf;

    fn entry(owner: &str, relative: &str, kind: TreeKind) -> TreeEntry {
        TreeEntry {
            owner: owner.to_owned(),
            source: PathBuf::from(owner).join(relative),
            relative: PathBuf::from(relative),
            kind,
        }
    }

    #[test]
    fn merge_inventory_allows_shared_directories_and_rejects_file_conflicts() {
        let shared_directories = [
            entry("demo", "assets", TreeKind::Directory),
            entry("docs", "assets", TreeKind::Directory),
            entry("demo", "assets/demo.css", TreeKind::File),
            entry("docs", "assets/docs.css", TreeKind::File),
        ];
        assert!(validate_merge_inventory(&shared_directories).is_ok());

        let duplicate_file = [
            entry("demo", "assets/search.js", TreeKind::File),
            entry("docs", "assets/search.js", TreeKind::File),
        ];
        assert!(validate_merge_inventory(&duplicate_file).is_err());

        let case_conflict = [
            entry("demo", "assets/Search.js", TreeKind::File),
            entry("docs", "assets/search.js", TreeKind::File),
        ];
        assert!(validate_merge_inventory(&case_conflict).is_err());

        let file_directory_conflict = [
            entry("demo", "assets", TreeKind::File),
            entry("docs", "assets/search.js", TreeKind::File),
        ];
        assert!(validate_merge_inventory(&file_directory_conflict).is_err());
    }
}
