use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::{Config, validate_base_path};
use crate::input::ProtectedInputPolicy;
use crate::{BuildOptions, Error, GenerationOptions, ShowcaseBuildOptions};

const STATE: &str = ".akibiyori-preview-state";
const OWNER: &str = "owner.json";
const LOCK: &str = "preview.lock";
const HEADS: &str = "heads.json";
const GENERATIONS: &str = "generations";
const MARKER: &str = ".generation.json";
const OWNER_VERSION: u32 = 1;
const HEADS_VERSION: u32 = 1;
const MARKER_VERSION: u32 = 1;

static UNIQUE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct OwnerRecord {
    version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    canonical_config: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lexical_input_root: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    canonical_input_root: Option<PathBuf>,
    base_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    showcase_manifest: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    showcase_root: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
struct Heads {
    version: u32,
    current: Option<String>,
    previous: Option<String>,
    latest_failed: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct GenerationMarker {
    version: u32,
    owner_id: String,
    generation_id: String,
}

pub(crate) struct OutputSession {
    state: PathBuf,
    owner_id: String,
    _lock: File,
    heads: Heads,
}

pub(crate) struct GenerationDirectory {
    pub id: String,
    pub root: PathBuf,
}

impl OutputSession {
    pub(crate) fn open(
        build: Option<&BuildOptions>,
        showcase: Option<&ShowcaseBuildOptions>,
        assets: Option<&Path>,
        generation: &GenerationOptions,
        protected_inputs: &ProtectedInputPolicy,
    ) -> Result<Self, Error> {
        match (build, showcase) {
            (Some(build), None) => validate_base_path(&build.base_path)?,
            (None, Some(showcase)) => validate_base_path(showcase.base_path())?,
            _ => {
                return Err(Error::Invalid(
                    "preview must have exactly one project or showcase target".into(),
                ));
            }
        }
        let root = protected_inputs.output_root().to_path_buf();
        match (build, showcase) {
            (Some(build), None) => {
                validate_boundaries(build, &root, assets, generation, protected_inputs)?
            }
            (None, Some(showcase)) => {
                validate_showcase_boundaries(showcase, &root, generation, protected_inputs)?
            }
            _ => {
                return Err(Error::Invalid(
                    "preview must have exactly one project or showcase target".into(),
                ));
            }
        }

        let root_existed = preflight_root(&root)?;
        if !root_existed {
            fs::create_dir_all(&root).map_err(|e| Error::write(&root, e))?;
        }
        let state = root.join(STATE);
        let state_existed = match fs::symlink_metadata(&state) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => true,
            Ok(_) => {
                return Err(Error::Invalid(
                    "preview state path must be a real directory".into(),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(Error::read(&state, error)),
        };
        if !state_existed {
            fs::create_dir(&state).map_err(|e| Error::write(&state, e))?;
        }
        let owner = owner_record(build, showcase)?;
        let owner_id = owner_id(&owner)?;
        let owner_path = state.join(OWNER);
        let lock_path = state.join(LOCK);
        let heads_path = state.join(HEADS);
        let generations_path = state.join(GENERATIONS);

        let state_entries = inspect_state(&state)?;
        let existing_owner = read_optional_regular::<OwnerRecord>(&owner_path)?;
        let existing_heads = read_optional_regular::<Heads>(&heads_path)?;
        if let Some(existing) = &existing_owner {
            if existing != &owner {
                return Err(Error::Invalid(format!(
                    "preview output {} belongs to a different config input root or base path; choose a fresh output",
                    root.display()
                )));
            }
            if existing_heads.is_none() {
                return Err(Error::Invalid(format!(
                    "preview output {} has an incomplete ownership record; choose a fresh output",
                    root.display()
                )));
            }
        } else {
            let only_empty_state = state_entries.is_empty();
            if !only_empty_state {
                return Err(Error::Invalid(format!(
                    "preview output {} contains an unowned or partially initialized state; choose a fresh output",
                    root.display()
                )));
            }
            if existing_heads.is_some() {
                return Err(Error::Invalid(
                    "preview heads exist without a matching owner record".into(),
                ));
            }
        }

        let lock = open_lock(&lock_path)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(Error::Invalid(format!(
                    "preview output {} is already in use",
                    root.display()
                )));
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(Error::write(&lock_path, error));
            }
        }

        if existing_owner.is_none() {
            write_new_json(&owner_path, &owner)?;
            write_new_json(
                &heads_path,
                &Heads {
                    version: HEADS_VERSION,
                    ..Heads::default()
                },
            )?;
        }
        let mut heads = existing_heads.unwrap_or(Heads {
            version: HEADS_VERSION,
            ..Heads::default()
        });
        if heads.version != HEADS_VERSION {
            return Err(Error::Invalid(
                "unsupported preview heads record version".into(),
            ));
        }
        validate_heads(&heads, &generations_path, &owner_id)?;
        if !generations_path.exists() {
            fs::create_dir(&generations_path).map_err(|e| Error::write(&generations_path, e))?;
        } else {
            validate_real_directory(&generations_path, "preview generation directory")?;
        }
        // Keep the decoded value in memory exactly as committed on disk. All updates
        // below go through atomic replacement before pruning any referenced tree.
        heads.version = HEADS_VERSION;
        let session = Self {
            state,
            owner_id,
            _lock: lock,
            heads,
        };
        session.prune(&BTreeSet::new())?;
        Ok(session)
    }

    pub(crate) fn create_generation(&self) -> Result<GenerationDirectory, Error> {
        let generations = self.state.join(GENERATIONS);
        validate_real_directory(&generations, "preview generation directory")?;
        for _ in 0..32 {
            let id = unique_id();
            let path = generations.join(&id);
            match fs::create_dir(&path) {
                Ok(()) => {
                    let marker = GenerationMarker {
                        version: MARKER_VERSION,
                        owner_id: self.owner_id.clone(),
                        generation_id: id.clone(),
                    };
                    write_new_json(&path.join(MARKER), &marker)?;
                    return Ok(GenerationDirectory { id, root: path });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(Error::write(&path, error)),
            }
        }
        Err(Error::Invalid(
            "could not allocate a unique preview generation directory".into(),
        ))
    }

    pub(crate) fn record_failure(&mut self, id: &str) -> Result<(), Error> {
        self.validate_generation(id)?;
        let mut next = self.heads.clone();
        next.latest_failed = Some(id.to_owned());
        self.commit_heads(next)
    }

    pub(crate) fn record_success(&mut self, id: &str) -> Result<(), Error> {
        self.validate_generation(id)?;
        let mut next = self.heads.clone();
        next.previous = next.current.take();
        next.current = Some(id.to_owned());
        self.commit_heads(next)
    }

    fn commit_heads(&mut self, next: Heads) -> Result<(), Error> {
        let path = self.state.join(HEADS);
        atomic_replace_json(&path, &next)?;
        self.heads = next;
        Ok(())
    }

    fn validate_generation(&self, id: &str) -> Result<(), Error> {
        let generations = self.state.join(GENERATIONS);
        let path = generations.join(id);
        validate_generation_marker(&path, id, &self.owner_id)?;
        Ok(())
    }

    pub(crate) fn prune(&self, pinned: &BTreeSet<String>) -> Result<(), Error> {
        let generations = self.state.join(GENERATIONS);
        let entries = fs::read_dir(&generations).map_err(|e| Error::read(&generations, e))?;
        let keep = self
            .heads
            .ids()
            .chain(pinned.iter().map(String::as_str))
            .collect::<BTreeSet<_>>();
        for entry in entries {
            let entry = entry.map_err(|e| Error::read(&generations, e))?;
            let candidate = entry.path();
            let metadata = match fs::symlink_metadata(&candidate) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(Error::read(&candidate, error)),
            };
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            if keep.contains(id.as_str()) {
                continue;
            }
            if validate_generation_marker(&candidate, &id, &self.owner_id).is_err() {
                continue;
            }
            fs::remove_dir_all(&candidate).map_err(|e| Error::write(&candidate, e))?;
        }
        Ok(())
    }
}

impl Heads {
    fn ids(&self) -> impl Iterator<Item = &str> {
        self.current
            .iter()
            .chain(self.previous.iter())
            .chain(self.latest_failed.iter())
            .map(String::as_str)
    }
}

fn preflight_root(root: &Path) -> Result<bool, Error> {
    match fs::symlink_metadata(root) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            let state = root.join(STATE);
            for entry in fs::read_dir(root).map_err(|e| Error::read(root, e))? {
                let entry = entry.map_err(|e| Error::read(root, e))?;
                if entry.path() != state {
                    return Err(Error::Invalid(format!(
                        "preview output {} contains an unowned entry; choose a fresh output",
                        root.display()
                    )));
                }
                validate_real_directory(&state, "preview state path")?;
            }
            Ok(true)
        }
        Ok(_) => Err(Error::Invalid(format!(
            "preview output {} must be a real directory, not a symlink or file",
            root.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(Error::read(root, error)),
    }
}

fn inspect_state(state: &Path) -> Result<BTreeSet<String>, Error> {
    let mut names = BTreeSet::new();
    for entry in fs::read_dir(state).map_err(|e| Error::read(state, e))? {
        let entry = entry.map_err(|e| Error::read(state, e))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|e| Error::read(&path, e))?;
        if metadata.file_type().is_symlink() {
            return Err(Error::Invalid(format!(
                "preview control path {} cannot be a symlink",
                path.display()
            )));
        }
        match name.as_str() {
            OWNER | LOCK | HEADS if metadata.is_file() => {}
            GENERATIONS if metadata.is_dir() => {}
            _ => {
                return Err(Error::Invalid(format!(
                    "preview state contains unowned or wrong-type entry {}; choose a fresh output",
                    path.display()
                )));
            }
        }
        names.insert(name);
    }
    Ok(names)
}

fn read_optional_regular<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>, Error> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
            let bytes = fs::read(path).map_err(|e| Error::read(path, e))?;
            serde_json::from_slice(&bytes).map(Some).map_err(|e| {
                Error::Invalid(format!(
                    "invalid preview record {}: {e}; choose a fresh output",
                    path.display()
                ))
            })
        }
        Ok(_) => Err(Error::Invalid(format!(
            "preview control {} must be a regular non-symlink file",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::read(path, error)),
    }
}

fn open_lock(path: &Path) -> Result<File, Error> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .map_err(|e| Error::write(path, e))
        }
        Ok(_) => Err(Error::Invalid(format!(
            "preview lock {} must be a regular non-symlink file",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut options = OpenOptions::new();
            options
                .create_new(true)
                .read(true)
                .write(true)
                .open(path)
                .map_err(|e| Error::write(path, e))
        }
        Err(error) => Err(Error::read(path, error)),
    }
}

fn write_new_json<T: Serialize>(path: &Path, value: &T) -> Result<(), Error> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    let mut file = options.open(path).map_err(|e| Error::write(path, e))?;
    write_json(&mut file, path, value)?;
    file.sync_all().map_err(|e| Error::write(path, e))
}

fn atomic_replace_json<T: Serialize>(path: &Path, value: &T) -> Result<(), Error> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::Invalid("preview record has no parent directory".into()))?;
    for _ in 0..32 {
        let temp = parent.join(format!(".head-tmp-{}", unique_id()));
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        match options.open(&temp) {
            Ok(mut file) => {
                write_json(&mut file, &temp, value)?;
                file.sync_all().map_err(|e| Error::write(&temp, e))?;
                fs::rename(&temp, path).map_err(|e| Error::write(path, e))?;
                return Ok(());
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(Error::write(&temp, error)),
        }
    }
    Err(Error::Invalid(
        "could not allocate a temporary preview record".into(),
    ))
}

fn write_json<T: Serialize>(file: &mut File, path: &Path, value: &T) -> Result<(), Error> {
    serde_json::to_writer(&mut *file, value).map_err(|e| {
        Error::Invalid(format!(
            "failed to encode preview record {}: {e}",
            path.display()
        ))
    })?;
    file.write_all(b"\n").map_err(|e| Error::write(path, e))
}

fn validate_heads(heads: &Heads, generations: &Path, owner_id: &str) -> Result<(), Error> {
    if heads.version != HEADS_VERSION {
        return Err(Error::Invalid(
            "unsupported preview heads record version".into(),
        ));
    }
    for id in heads.ids() {
        validate_generation_marker(&generations.join(id), id, owner_id)?;
    }
    Ok(())
}

fn validate_generation_marker(path: &Path, id: &str, owner_id: &str) -> Result<(), Error> {
    if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit() || byte == b'-') {
        return Err(Error::Invalid(
            "preview generation identifier contains unsafe path characters".into(),
        ));
    }
    validate_real_directory(path, "preview generation")?;
    let marker_path = path.join(MARKER);
    let metadata = fs::symlink_metadata(&marker_path).map_err(|e| Error::read(&marker_path, e))?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(Error::Invalid(format!(
            "preview generation marker {} must be a regular file",
            marker_path.display()
        )));
    }
    let marker: GenerationMarker =
        serde_json::from_slice(&fs::read(&marker_path).map_err(|e| Error::read(&marker_path, e))?)
            .map_err(|e| {
                Error::Invalid(format!(
                    "invalid preview generation marker {}: {e}",
                    marker_path.display()
                ))
            })?;
    if marker.version != MARKER_VERSION || marker.owner_id != owner_id || marker.generation_id != id
    {
        return Err(Error::Invalid(format!(
            "preview generation {} does not match this output owner",
            path.display()
        )));
    }
    Ok(())
}

fn validate_real_directory(path: &Path, label: &str) -> Result<(), Error> {
    let metadata = fs::symlink_metadata(path).map_err(|e| Error::read(path, e))?;
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "{label} {} must be a real directory",
            path.display()
        )))
    }
}

fn owner_record(
    build: Option<&BuildOptions>,
    showcase: Option<&ShowcaseBuildOptions>,
) -> Result<OwnerRecord, Error> {
    match (build, showcase) {
        (Some(build), None) => {
            let config = absolute(&build.config)?;
            let canonical_config = config.canonicalize().map_err(|e| Error::read(&config, e))?;
            let lexical_input_root = config
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf();
            let canonical_input_root = lexical_input_root
                .canonicalize()
                .map_err(|e| Error::read(&lexical_input_root, e))?;
            Ok(OwnerRecord {
                version: OWNER_VERSION,
                canonical_config: Some(canonical_config),
                lexical_input_root: Some(lexical_input_root),
                canonical_input_root: Some(canonical_input_root),
                base_path: build.base_path.clone(),
                owner_kind: None,
                showcase_manifest: None,
                showcase_root: None,
            })
        }
        (None, Some(showcase)) => {
            let manifest = absolute(showcase.manifest())?;
            let canonical_manifest = manifest
                .canonicalize()
                .map_err(|error| Error::read(&manifest, error))?;
            let lexical_root = manifest
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf();
            let canonical_root = lexical_root
                .canonicalize()
                .map_err(|error| Error::read(&lexical_root, error))?;
            Ok(OwnerRecord {
                version: OWNER_VERSION,
                canonical_config: None,
                lexical_input_root: None,
                canonical_input_root: None,
                base_path: showcase.base_path().to_owned(),
                owner_kind: Some("showcase".to_owned()),
                showcase_manifest: Some(canonical_manifest),
                showcase_root: Some(canonical_root),
            })
        }
        _ => Err(Error::Invalid(
            "preview must have exactly one project or showcase owner".into(),
        )),
    }
}

fn owner_id(owner: &OwnerRecord) -> Result<String, Error> {
    let bytes = serde_json::to_vec(owner)
        .map_err(|e| Error::Invalid(format!("failed to encode preview owner: {e}")))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

pub(crate) fn resolve_prospective(path: &Path) -> Result<PathBuf, Error> {
    let absolute = absolute(path)?;
    match fs::symlink_metadata(&absolute) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(Error::Invalid(format!(
                "preview output {} cannot be a symlink",
                absolute.display()
            )));
        }
        Ok(metadata) if !metadata.is_dir() => {
            return Err(Error::Invalid(format!(
                "preview output {} must be a directory",
                absolute.display()
            )));
        }
        Ok(_) => {
            return absolute
                .canonicalize()
                .map_err(|error| Error::read(&absolute, error));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(Error::read(&absolute, error)),
    }
    let mut ancestor = absolute.as_path();
    let mut suffix = Vec::new();
    loop {
        match fs::symlink_metadata(ancestor) {
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let name = ancestor.file_name().ok_or_else(|| {
                    Error::Invalid(format!(
                        "cannot resolve prospective preview output {}",
                        absolute.display()
                    ))
                })?;
                suffix.push(name.to_os_string());
                ancestor = ancestor.parent().ok_or_else(|| {
                    Error::Invalid(format!(
                        "cannot resolve prospective preview output {}",
                        absolute.display()
                    ))
                })?;
            }
            Err(error) => return Err(Error::read(ancestor, error)),
        }
    }
    let mut physical = ancestor
        .canonicalize()
        .map_err(|error| Error::read(ancestor, error))?;
    for part in suffix.into_iter().rev() {
        physical.push(part);
    }
    Ok(physical)
}

fn validate_boundaries(
    build: &BuildOptions,
    output: &Path,
    assets: Option<&Path>,
    generation: &GenerationOptions,
    protected_inputs: &ProtectedInputPolicy,
) -> Result<(), Error> {
    let config_path = absolute(&build.config)?;
    let config = config_path
        .canonicalize()
        .map_err(|e| Error::read(&config_path, e))?;
    reject_containment(
        output,
        &config,
        "preview output cannot contain the config input",
    )?;
    let (selection, input_root) = Config::load_with_policy(&build.config, Some(protected_inputs))?;
    let allowed_inputs = selection
        .contracts
        .iter()
        .map(|entry| &entry.path)
        .chain(selection.pages.iter().map(|entry| &entry.source))
        .map(|path| input_root.join(path))
        .collect::<Vec<_>>();
    for input in allowed_inputs {
        reject_allowed_input(output, &input, "authored input")?;
    }
    let mut confined_inputs = Vec::new();
    if let Some(icon) = &selection.brand_icon {
        confined_inputs.push(crate::input::ConfinedInput {
            root: input_root.clone(),
            relative: icon.clone(),
        });
    }
    if let Some(pack) = &selection.icon_pack {
        for (name, _) in crate::icons::PNG_FILES {
            confined_inputs.push(crate::input::ConfinedInput {
                root: input_root.clone(),
                relative: pack.directory.join(name),
            });
        }
        confined_inputs.push(crate::input::ConfinedInput {
            root: input_root.clone(),
            relative: pack.directory.join("favicon.ico"),
        });
    }
    confined_inputs.extend(
        selection
            .theme
            .preview_inputs_with_policy(&input_root, Some(protected_inputs))?,
    );
    for input in confined_inputs {
        protected_inputs.check_confined(&input.root, &input.relative, "confined authored input")?;
        reject_containment(
            output,
            &absolute(&input.root.join(input.relative))?,
            "preview output cannot contain an authored input",
        )?;
    }
    if let Some(showcase) = generation.preview_showcase() {
        let showcase_inputs =
            crate::showcase::preview_inputs_with_policy(showcase, Some(protected_inputs))?;
        for input in showcase_inputs.allowed {
            reject_allowed_input(output, &input, "showcase input")?;
        }
        for input in showcase_inputs.confined {
            protected_inputs.check_confined(
                &input.root,
                &input.relative,
                "showcase theme input",
            )?;
            reject_containment(
                output,
                &absolute(&input.root.join(input.relative))?,
                "preview output cannot contain a showcase input",
            )?;
        }
    }
    if let Some(assets) = assets {
        let assets = absolute(assets)?;
        let metadata = fs::symlink_metadata(&assets).map_err(|e| Error::read(&assets, e))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(Error::Invalid(
                "preview assets must be a real directory".into(),
            ));
        }
        let assets_physical = assets.canonicalize().map_err(|e| Error::read(&assets, e))?;
        validate_asset_output_boundary(protected_inputs.output_root(), &assets)?;
        if config.starts_with(&assets_physical) {
            return Err(Error::Invalid(
                "preview assets cannot contain the config tree".into(),
            ));
        }
    }
    Ok(())
}

fn validate_showcase_boundaries(
    showcase: &ShowcaseBuildOptions,
    output: &Path,
    generation: &GenerationOptions,
    protected_inputs: &ProtectedInputPolicy,
) -> Result<(), Error> {
    let manifest = showcase.manifest();
    let plan = crate::showcase::ShowcasePlan::load(
        manifest,
        generation.expected_showcase_sites(),
        Some(protected_inputs),
    )?;
    for member in plan.members() {
        let mut build = BuildOptions::new(&member.config_path, output);
        build.base_path = format!("{}{}", showcase.base_path(), member.mount);
        validate_boundaries(
            &build,
            output,
            None,
            &GenerationOptions::default(),
            protected_inputs,
        )?;
    }
    reject_allowed_input(output, manifest, "showcase manifest")?;
    let declared =
        crate::showcase::preview_manifest_inputs_with_policy(manifest, Some(protected_inputs))?;
    for input in declared.allowed {
        reject_allowed_input(output, &input, "showcase input")?;
    }
    for input in declared.confined {
        protected_inputs.check_confined(&input.root, &input.relative, "showcase theme input")?;
        reject_containment(
            output,
            &absolute(&input.root.join(input.relative))?,
            "preview output cannot contain a showcase input",
        )?;
    }
    Ok(())
}

fn reject_allowed_input(output: &Path, input: &Path, label: &str) -> Result<(), Error> {
    let lexical = absolute(input)?;
    reject_containment(
        output,
        &lexical,
        &format!("preview output cannot contain a {label}"),
    )?;
    if let Ok(canonical) = lexical.canonicalize() {
        reject_containment(
            output,
            &canonical,
            &format!("preview output cannot contain a {label}"),
        )?;
    }
    Ok(())
}

pub(super) fn validate_asset_output_boundary(output: &Path, assets: &Path) -> Result<(), Error> {
    let assets = absolute(assets)?;
    let metadata = fs::symlink_metadata(&assets).map_err(|e| Error::read(&assets, e))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(Error::Invalid(
            "preview assets must be a real directory".into(),
        ));
    }
    let assets_physical = assets.canonicalize().map_err(|e| Error::read(&assets, e))?;
    if output.starts_with(&assets_physical) || assets_physical.starts_with(output) {
        return Err(Error::Invalid(
            "preview assets and output trees must not overlap".into(),
        ));
    }
    Ok(())
}

fn reject_containment(output: &Path, input: &Path, message: &str) -> Result<(), Error> {
    if input.starts_with(output) {
        Err(Error::Invalid(message.into()))
    } else {
        Ok(())
    }
}

fn absolute(path: &Path) -> Result<PathBuf, Error> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|e| Error::Invalid(format!("failed to resolve current directory: {e}")))
    }
}

fn unique_id() -> String {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let serial = UNIQUE.fetch_add(1, Ordering::Relaxed);
    format!("{time}-{}-{serial}", std::process::id())
}
