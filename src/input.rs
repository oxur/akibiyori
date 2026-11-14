//! Bounded, source-order-preserving contract input readers.

#[cfg(feature = "live-preview")]
use std::collections::{BTreeMap, BTreeSet};
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::de::{self, Deserialize, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value, value::RawValue};
use yaml_rust2::parser::{Event, Parser};
use yaml_rust2::scanner::{Marker, TScalarStyle};

use crate::Error;

const MAX_INPUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_DEPTH: usize = 64;
const MAX_NODES: usize = 1_000_000;
const MAX_SCALAR_BYTES: usize = 4 * 1024 * 1024;

/// Preview-only boundary for original authored inputs. It is deliberately
/// carried through generation options rather than inferred from a generation
/// output directory, which is itself inside the managed preview root.
#[derive(Debug, Clone)]
pub(crate) struct ProtectedInputPolicy {
    output_root: PathBuf,
    assets_root: Option<PathBuf>,
    #[cfg(feature = "live-preview")]
    asset_symlink_targets: BTreeMap<PathBuf, PathBuf>,
}

/// Original logical requests retained for recovery. Filesystem identities and
/// observations are intentionally absent; those are rebuilt on every refresh.
#[cfg(feature = "live-preview")]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct InputDeclarations {
    pub(crate) allowed: BTreeSet<PathBuf>,
    pub(crate) confined: BTreeSet<ConfinedInput>,
    pub(crate) asset_roots: BTreeSet<PathBuf>,
    pub(crate) errors: BTreeMap<PathBuf, String>,
}

#[cfg(feature = "live-preview")]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ConfinedInput {
    pub(crate) root: PathBuf,
    pub(crate) relative: PathBuf,
}

#[cfg(feature = "live-preview")]
impl InputDeclarations {
    pub(crate) fn union(&self, other: &Self) -> Self {
        let mut combined = self.clone();
        combined.allowed.extend(other.allowed.iter().cloned());
        combined.confined.extend(other.confined.iter().cloned());
        combined
            .asset_roots
            .extend(other.asset_roots.iter().cloned());
        // Discovery errors describe the current authored observation, not a
        // durable declaration that should survive a later valid refresh.
        combined.errors = other.errors.clone();
        combined
    }
}

impl ProtectedInputPolicy {
    #[cfg(feature = "live-preview")]
    pub(crate) fn from_output_root(
        output_root: PathBuf,
        assets: Option<&Path>,
    ) -> Result<Self, Error> {
        if !output_root.is_absolute() {
            return Err(Error::Invalid(
                "bound preview output root must be absolute".into(),
            ));
        }
        let assets_root = if let Some(assets_root) = assets {
            let logical = absolute_normalized(assets_root)?;
            let metadata =
                fs::symlink_metadata(&logical).map_err(|error| Error::read(&logical, error))?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(Error::Invalid(
                    "preview assets must be a real directory".into(),
                ));
            }
            let physical = logical
                .canonicalize()
                .map_err(|error| Error::read(&logical, error))?;
            if physical.starts_with(&output_root) || output_root.starts_with(&physical) {
                return Err(Error::Invalid(
                    "preview assets and output trees must not overlap".into(),
                ));
            }
            Some((physical, asset_symlink_targets(&logical)?))
        } else {
            None
        };
        let (assets_root, asset_symlink_targets) = match assets_root {
            Some((root, links)) => (Some(root), links),
            None => (None, BTreeMap::new()),
        };
        Ok(Self {
            output_root,
            assets_root,
            asset_symlink_targets,
        })
    }

    #[cfg(feature = "live-preview")]
    pub(crate) fn output_root(&self) -> &Path {
        &self.output_root
    }

    #[cfg(feature = "live-preview")]
    pub(crate) fn assets_root(&self) -> Option<&Path> {
        self.assets_root.as_deref()
    }

    #[cfg(feature = "live-preview")]
    pub(crate) fn check_asset_root(&self, path: &Path) -> Result<(), Error> {
        let Some(bound) = &self.assets_root else {
            return Err(Error::Invalid(
                "preview has no bound assets directory".into(),
            ));
        };
        let logical = absolute_normalized(path)?;
        let metadata =
            fs::symlink_metadata(&logical).map_err(|error| Error::read(&logical, error))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(Error::Invalid(format!(
                "preview assets must remain a real directory: {}",
                logical.display()
            )));
        }
        let current = logical
            .canonicalize()
            .map_err(|error| Error::read(&logical, error))?;
        if &current == bound {
            Ok(())
        } else {
            Err(Error::Invalid(format!(
                "preview assets path changed physical location: {}",
                logical.display()
            )))
        }
    }

    #[cfg(feature = "live-preview")]
    pub(crate) fn rejected_asset_anchor(&self, path: &Path) -> Result<PathBuf, Error> {
        let logical = absolute_normalized(path)?;
        let mut prefix = PathBuf::new();
        for component in logical.components() {
            prefix.push(component.as_os_str());
            let metadata = match fs::symlink_metadata(&prefix) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(error) => return Err(Error::read(&prefix, error)),
            };
            if metadata.file_type().is_symlink() {
                let target = fs::read_link(&prefix).map_err(|error| Error::read(&prefix, error))?;
                if self.asset_symlink_targets.get(&prefix) != Some(&target) {
                    return Ok(prefix);
                }
            }
        }
        Ok(logical)
    }

    pub(crate) fn check_allowed(&self, path: &Path, label: &str) -> Result<(), Error> {
        let lexical = absolute_normalized(path)?;
        self.reject_output_path(&lexical, label)?;
        let physical = resolve_prospective(&lexical)?;
        self.reject_output_path(&physical, label)
    }

    /// Check a confined input without resolving through a forbidden link.
    /// The existing trusted reader will reject such a link; this method only
    /// ensures that the authored spelling itself is outside managed output.
    pub(crate) fn check_confined(
        &self,
        root: &Path,
        relative: &Path,
        label: &str,
    ) -> Result<(), Error> {
        let mut path = absolute_normalized(root)?;
        self.reject_output_path(&path, label)?;
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() => return Ok(()),
            Ok(metadata) => {
                let physical = path
                    .canonicalize()
                    .map_err(|error| Error::read(&path, error))?;
                self.reject_output_path(&physical, label)?;
                if !metadata.is_dir() {
                    return Ok(());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.check_allowed(&path, label)?;
                return Ok(());
            }
            Err(error) => return Err(Error::read(&path, error)),
        }
        let components = relative.components().collect::<Vec<_>>();
        for (index, component) in components.iter().enumerate() {
            let Component::Normal(name) = component else {
                return Err(Error::Invalid(format!(
                    "{label} path must be relative and contain only normal components"
                )));
            };
            path.push(name);
            self.reject_output_path(&path, label)?;
            match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.file_type().is_symlink() => return Ok(()),
                Ok(metadata) => {
                    let physical = path
                        .canonicalize()
                        .map_err(|error| Error::read(&path, error))?;
                    self.reject_output_path(&physical, label)?;
                    let terminal = index + 1 == components.len();
                    if (!terminal && !metadata.is_dir()) || (terminal && !metadata.is_file()) {
                        // Structural invalidity belongs to the confined-role
                        // collector, which records this node opaquely and
                        // watches its trusted parent for repair.
                        return Ok(());
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    self.check_allowed(&path, label)?;
                    return Ok(());
                }
                Err(error) => return Err(Error::read(&path, error)),
            }
        }
        Ok(())
    }

    pub(crate) fn check_config_path(&self, path: &Path) -> Result<(), Error> {
        self.check_allowed(path, "config input")?;
        let config = absolute_normalized(path)?;
        if let Some(assets) = &self.assets_root {
            let config_physical = resolve_prospective(&config)?;
            if config_physical.starts_with(assets) {
                return Err(Error::Invalid(
                    "preview assets cannot contain a config input tree".into(),
                ));
            }
        }
        Ok(())
    }

    fn reject_output_path(&self, path: &Path, label: &str) -> Result<(), Error> {
        if path.starts_with(&self.output_root) {
            Err(Error::Invalid(format!(
                "{label} cannot be read from managed preview output: {}",
                path.display()
            )))
        } else {
            Ok(())
        }
    }
}

#[cfg(feature = "live-preview")]
fn asset_symlink_targets(path: &Path) -> Result<BTreeMap<PathBuf, PathBuf>, Error> {
    let mut links = BTreeMap::new();
    let mut prefix = PathBuf::new();
    for component in path.components() {
        prefix.push(component.as_os_str());
        let metadata =
            fs::symlink_metadata(&prefix).map_err(|error| Error::read(&prefix, error))?;
        if metadata.file_type().is_symlink() {
            let target = fs::read_link(&prefix).map_err(|error| Error::read(&prefix, error))?;
            links.insert(prefix.clone(), target);
        }
    }
    Ok(links)
}

pub(crate) fn ensure_regular_file(path: &Path, label: &str) -> Result<(), Error> {
    let metadata = fs::metadata(path).map_err(|error| Error::read(path, error))?;
    if metadata.is_file() {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "{label} must be a regular file: {}",
            path.display()
        )))
    }
}

fn absolute_normalized(path: &Path) -> Result<PathBuf, Error> {
    Ok(if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| {
                Error::Invalid(format!("failed to resolve current directory: {error}"))
            })?
            .join(path)
    })
}

/// Resolve an existing or missing leaf through all existing symlink ancestors.
/// This is used only to compare a candidate with the managed preview root.
pub(crate) fn resolve_prospective(path: &Path) -> Result<PathBuf, Error> {
    let absolute = absolute_normalized(path)?;
    resolve_prospective_inner(&absolute, 32)
}

fn resolve_prospective_inner(path: &Path, links_left: usize) -> Result<PathBuf, Error> {
    if links_left == 0 {
        return Err(Error::Invalid(format!(
            "too many symbolic links while resolving input {}",
            path.display()
        )));
    }
    if let Ok(canonical) = path.canonicalize() {
        return Ok(canonical);
    }
    let mut ancestor = path;
    let mut suffix = VecDeque::new();
    loop {
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let target =
                    fs::read_link(ancestor).map_err(|error| Error::read(ancestor, error))?;
                let mut resolved = if target.is_absolute() {
                    target
                } else {
                    ancestor.parent().unwrap_or(Path::new("/")).join(target)
                };
                for name in &suffix {
                    resolved.push(name);
                }
                return resolve_prospective_inner(&absolute_normalized(&resolved)?, links_left - 1);
            }
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if matches!(
                    ancestor.components().next_back(),
                    Some(Component::CurDir | Component::ParentDir)
                ) {
                    return Err(Error::Invalid(format!(
                        "cannot resolve a dot segment after a missing input component in {}",
                        path.display()
                    )));
                }
                let Some(name) = ancestor.file_name() else {
                    return Err(Error::read(path, error));
                };
                if name == "." || name == ".." {
                    return Err(Error::Invalid(format!(
                        "cannot resolve a dot segment after a missing input component in {}",
                        path.display()
                    )));
                }
                suffix.push_front(name.to_os_string());
                let Some(parent) = ancestor.parent() else {
                    return Err(Error::read(path, error));
                };
                ancestor = parent;
            }
            Err(error) => return Err(Error::read(ancestor, error)),
        }
    }
    let mut physical = ancestor
        .canonicalize()
        .map_err(|error| Error::read(ancestor, error))?;
    for name in suffix {
        physical.push(name);
    }
    Ok(physical)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputFormat {
    Json,
    Yaml,
}

#[derive(Clone, Copy)]
struct Limits {
    bytes: usize,
    depth: usize,
    nodes: usize,
    scalar_bytes: usize,
}

const DEFAULT_LIMITS: Limits = Limits {
    bytes: MAX_INPUT_BYTES,
    depth: MAX_DEPTH,
    nodes: MAX_NODES,
    scalar_bytes: MAX_SCALAR_BYTES,
};

pub(crate) fn read_contract(path: &Path) -> Result<Value, Error> {
    ensure_regular_file(path, "OpenAPI contract input")?;
    let file = std::fs::File::open(path).map_err(|error| Error::read(path, error))?;
    let mut bytes = Vec::new();
    file.take((DEFAULT_LIMITS.bytes + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| Error::read(path, error))?;
    if bytes.len() > DEFAULT_LIMITS.bytes {
        return Err(input_error(
            path,
            format!("input exceeds {} byte limit", DEFAULT_LIMITS.bytes),
        ));
    }
    match input_format(path)? {
        InputFormat::Json => parse_json(path, &bytes, DEFAULT_LIMITS),
        InputFormat::Yaml => parse_yaml(path, &bytes, DEFAULT_LIMITS),
    }
}

pub(crate) fn input_format(path: &Path) -> Result<InputFormat, Error> {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    if extension.eq_ignore_ascii_case("json") {
        Ok(InputFormat::Json)
    } else if extension.eq_ignore_ascii_case("yaml") || extension.eq_ignore_ascii_case("yml") {
        Ok(InputFormat::Yaml)
    } else {
        Err(input_error(
            path,
            format!("unsupported contract extension {extension:?}; expected .json, .yaml, or .yml"),
        ))
    }
}

fn parse_json(path: &Path, bytes: &[u8], limits: Limits) -> Result<Value, Error> {
    if bytes.len() > limits.bytes {
        return Err(input_error(
            path,
            format!("input exceeds {} byte limit", limits.bytes),
        ));
    }
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let raw = <&RawValue>::deserialize(&mut deserializer).map_err(|source| Error::Json {
        path: path.to_path_buf(),
        source,
    })?;
    deserializer.end().map_err(|source| Error::Json {
        path: path.to_path_buf(),
        source,
    })?;
    let mut budget = JsonBudget {
        nodes: 0,
        first_value_error: None,
    };
    match parse_json_value(path, raw.get(), 0, &mut budget, limits) {
        Ok(value) => Ok(value),
        Err(source) => Err(Error::Json {
            path: path.to_path_buf(),
            source: budget.first_value_error.take().unwrap_or(source),
        }),
    }
}

struct JsonBudget {
    nodes: usize,
    first_value_error: Option<serde_json::Error>,
}

impl JsonBudget {
    fn preserve_first_error(&mut self, source: serde_json::Error) {
        if self.first_value_error.is_none() {
            self.first_value_error = Some(source);
        }
    }

    fn count(&mut self, count: usize, limits: Limits) -> Result<(), serde_json::Error> {
        self.nodes = self
            .nodes
            .checked_add(count)
            .ok_or_else(|| json_custom("JSON node count overflow"))?;
        if self.nodes > limits.nodes {
            return Err(json_custom(format!(
                "value exceeds {} node limit",
                limits.nodes
            )));
        }
        Ok(())
    }
}

fn parse_json_value(
    path: &Path,
    raw: &str,
    depth: usize,
    budget: &mut JsonBudget,
    limits: Limits,
) -> Result<Value, serde_json::Error> {
    if depth > limits.depth {
        return Err(json_custom(format!(
            "nesting exceeds {} level limit",
            limits.depth
        )));
    }
    match raw.trim_start().as_bytes().first() {
        Some(b'{') => {
            let mut deserializer = serde_json::Deserializer::from_str(raw);
            let object = JsonObjectSeed {
                path,
                depth,
                budget,
                limits,
            }
            .deserialize(&mut deserializer)?;
            deserializer.end()?;
            Ok(Value::Object(object))
        }
        Some(b'[') => {
            let mut deserializer = serde_json::Deserializer::from_str(raw);
            let array = JsonArraySeed {
                path,
                depth,
                budget,
                limits,
            }
            .deserialize(&mut deserializer)?;
            deserializer.end()?;
            Ok(Value::Array(array))
        }
        _ => {
            if raw.len() > limits.scalar_bytes && !raw.trim_start().starts_with('"') {
                return Err(json_custom(format!(
                    "numeric scalar exceeds {} byte limit",
                    limits.scalar_bytes
                )));
            }
            budget.count(1, limits)?;
            let value: Value = serde_json::from_str(raw)?;
            if value
                .as_str()
                .is_some_and(|value| value.len() > limits.scalar_bytes)
            {
                return Err(json_custom(format!(
                    "decoded scalar exceeds {} byte limit",
                    limits.scalar_bytes
                )));
            }
            Ok(value)
        }
    }
}

struct JsonObjectSeed<'a> {
    path: &'a Path,
    depth: usize,
    budget: &'a mut JsonBudget,
    limits: Limits,
}

impl<'de> DeserializeSeed<'de> for JsonObjectSeed<'_> {
    type Value = Map<String, Value>;
    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        if self.depth >= self.limits.depth {
            return Err(de::Error::custom(format!(
                "nesting exceeds {} level limit",
                self.limits.depth
            )));
        }
        self.budget
            .count(1, self.limits)
            .map_err(de::Error::custom)?;
        deserializer.deserialize_map(JsonObjectVisitor {
            path: self.path,
            depth: self.depth + 1,
            budget: self.budget,
            limits: self.limits,
        })
    }
}

struct JsonObjectVisitor<'a> {
    path: &'a Path,
    depth: usize,
    budget: &'a mut JsonBudget,
    limits: Limits,
}

impl<'de> Visitor<'de> for JsonObjectVisitor<'_> {
    type Value = Map<String, Value>;
    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a JSON object with unique keys")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut values = Map::new();
        let mut keys = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if key.len() > self.limits.scalar_bytes {
                return Err(de::Error::custom(format!(
                    "decoded key exceeds {} byte limit",
                    self.limits.scalar_bytes
                )));
            }
            if !keys.insert(key.clone()) {
                return Err(de::Error::custom(format!("duplicate object key {key:?}")));
            }
            self.budget
                .count(1, self.limits)
                .map_err(de::Error::custom)?;
            let raw = map.next_value::<&RawValue>()?;
            let value = match parse_json_value(
                self.path,
                raw.get(),
                self.depth,
                self.budget,
                self.limits,
            ) {
                Ok(value) => value,
                Err(source) => {
                    self.budget.preserve_first_error(source);
                    return Err(de::Error::custom("nested JSON value decode failed"));
                }
            };
            values.insert(key, value);
        }
        Ok(values)
    }
}

struct JsonArraySeed<'a> {
    path: &'a Path,
    depth: usize,
    budget: &'a mut JsonBudget,
    limits: Limits,
}

impl<'de> DeserializeSeed<'de> for JsonArraySeed<'_> {
    type Value = Vec<Value>;
    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        if self.depth >= self.limits.depth {
            return Err(de::Error::custom(format!(
                "nesting exceeds {} level limit",
                self.limits.depth
            )));
        }
        self.budget
            .count(1, self.limits)
            .map_err(de::Error::custom)?;
        deserializer.deserialize_seq(JsonArrayVisitor {
            path: self.path,
            depth: self.depth + 1,
            budget: self.budget,
            limits: self.limits,
        })
    }
}

struct JsonArrayVisitor<'a> {
    path: &'a Path,
    depth: usize,
    budget: &'a mut JsonBudget,
    limits: Limits,
}
impl<'de> Visitor<'de> for JsonArrayVisitor<'_> {
    type Value = Vec<Value>;
    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a JSON array")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut values = Vec::new();
        while let Some(raw) = seq.next_element::<&RawValue>()? {
            let value = match parse_json_value(
                self.path,
                raw.get(),
                self.depth,
                self.budget,
                self.limits,
            ) {
                Ok(value) => value,
                Err(source) => {
                    self.budget.preserve_first_error(source);
                    return Err(de::Error::custom("nested JSON value decode failed"));
                }
            };
            values.push(value);
        }
        Ok(values)
    }
}

fn json_custom(message: impl std::fmt::Display) -> serde_json::Error {
    <serde_json::Error as de::Error>::custom(message)
}

enum Frame {
    Sequence(Vec<Value>),
    Mapping {
        values: Map<String, Value>,
        key: Option<String>,
    },
}

fn parse_yaml(path: &Path, bytes: &[u8], limits: Limits) -> Result<Value, Error> {
    if bytes.len() > limits.bytes {
        return Err(input_error(
            path,
            format!("input exceeds {} byte limit", limits.bytes),
        ));
    }
    let source = std::str::from_utf8(bytes)
        .map_err(|error| input_error(path, format!("YAML must be UTF-8: {error}")))?;
    if source
        .lines()
        .any(|line| line.starts_with("%YAML") || line.starts_with("%TAG"))
    {
        return Err(input_error(path, "YAML directives are unsupported"));
    }
    let mut parser = Parser::new_from_str(source);
    let mut frames: Vec<Frame> = Vec::new();
    let mut root = None;
    let mut nodes = 0usize;
    let mut documents = 0usize;
    loop {
        let (event, marker) = parser
            .next_token()
            .map_err(|error| yaml_error(path, *error.marker(), error.info()))?;
        match event {
            Event::StreamStart | Event::Nothing => {}
            Event::DocumentStart => {
                documents += 1;
                if documents != 1 || root.is_some() {
                    return Err(yaml_error(
                        path,
                        marker,
                        "multiple YAML documents are unsupported",
                    ));
                }
            }
            Event::DocumentEnd => {
                if !frames.is_empty() || root.is_none() {
                    return Err(yaml_error(
                        path,
                        marker,
                        "YAML document must contain one complete root value",
                    ));
                }
            }
            Event::MappingStart(anchor, tag) => {
                reject_yaml_features(path, marker, anchor, tag.is_some())?;
                push_collection(
                    path,
                    marker,
                    &mut frames,
                    &mut nodes,
                    limits,
                    Frame::Mapping {
                        values: Map::new(),
                        key: None,
                    },
                )?;
            }
            Event::SequenceStart(anchor, tag) => {
                reject_yaml_features(path, marker, anchor, tag.is_some())?;
                push_collection(
                    path,
                    marker,
                    &mut frames,
                    &mut nodes,
                    limits,
                    Frame::Sequence(Vec::new()),
                )?;
            }
            Event::MappingEnd => {
                let Some(Frame::Mapping { values, key: None }) = frames.pop() else {
                    return Err(yaml_error(path, marker, "malformed YAML mapping"));
                };
                attach(path, marker, Value::Object(values), &mut frames, &mut root)?;
            }
            Event::SequenceEnd => {
                let Some(Frame::Sequence(values)) = frames.pop() else {
                    return Err(yaml_error(path, marker, "malformed YAML sequence"));
                };
                attach(path, marker, Value::Array(values), &mut frames, &mut root)?;
            }
            Event::Scalar(value, style, anchor, tag) => {
                reject_yaml_features(path, marker, anchor, tag.is_some())?;
                nodes += 1;
                if nodes > limits.nodes {
                    return Err(yaml_error(
                        path,
                        marker,
                        format!("value exceeds {} node limit", limits.nodes),
                    ));
                }
                if value.len() > limits.scalar_bytes {
                    return Err(yaml_error(
                        path,
                        marker,
                        format!("decoded scalar exceeds {} byte limit", limits.scalar_bytes),
                    ));
                }
                if let Some(Frame::Mapping { key: None, .. }) = frames.last() {
                    let key = yaml_key(path, marker, &value, style)?;
                    let Some(Frame::Mapping { key: slot, .. }) = frames.last_mut() else {
                        unreachable!()
                    };
                    *slot = Some(key);
                } else {
                    let scalar = yaml_scalar(path, marker, &value, style)?;
                    attach(path, marker, scalar, &mut frames, &mut root)?;
                }
            }
            Event::Alias(_) => {
                return Err(yaml_error(path, marker, "YAML aliases are unsupported"));
            }
            Event::StreamEnd => break,
        }
        if frames.len() > limits.depth {
            return Err(yaml_error(
                path,
                marker,
                format!("nesting exceeds {} level limit", limits.depth),
            ));
        }
    }
    if documents != 1 || !frames.is_empty() {
        return Err(input_error(
            path,
            "YAML must contain exactly one complete document",
        ));
    }
    root.ok_or_else(|| input_error(path, "YAML document is empty"))
}

fn push_collection(
    path: &Path,
    marker: Marker,
    frames: &mut Vec<Frame>,
    nodes: &mut usize,
    limits: Limits,
    frame: Frame,
) -> Result<(), Error> {
    *nodes += 1;
    if *nodes > limits.nodes {
        return Err(yaml_error(
            path,
            marker,
            format!("value exceeds {} node limit", limits.nodes),
        ));
    }
    frames.push(frame);
    Ok(())
}

fn attach(
    path: &Path,
    marker: Marker,
    value: Value,
    frames: &mut [Frame],
    root: &mut Option<Value>,
) -> Result<(), Error> {
    if let Some(frame) = frames.last_mut() {
        match frame {
            Frame::Sequence(values) => values.push(value),
            Frame::Mapping { values, key } => {
                let Some(key) = key.take() else {
                    return Err(yaml_error(path, marker, "mapping value has no string key"));
                };
                if values.contains_key(&key) {
                    return Err(yaml_error(
                        path,
                        marker,
                        format!("duplicate mapping key {key:?}"),
                    ));
                }
                values.insert(key, value);
            }
        }
    } else if root.replace(value).is_some() {
        return Err(yaml_error(
            path,
            marker,
            "multiple root values are unsupported",
        ));
    }
    Ok(())
}

fn reject_yaml_features(
    path: &Path,
    marker: Marker,
    anchor: usize,
    has_tag: bool,
) -> Result<(), Error> {
    if anchor != 0 {
        return Err(yaml_error(path, marker, "YAML anchors are unsupported"));
    }
    if has_tag {
        return Err(yaml_error(
            path,
            marker,
            "YAML explicit tags are unsupported",
        ));
    }
    Ok(())
}

fn yaml_key(
    path: &Path,
    marker: Marker,
    value: &str,
    style: TScalarStyle,
) -> Result<String, Error> {
    if value == "<<" {
        return Err(yaml_error(path, marker, "YAML merge keys are unsupported"));
    }
    if style == TScalarStyle::Plain
        && !matches!(yaml_scalar(path, marker, value, style)?, Value::String(_))
    {
        return Err(yaml_error(
            path,
            marker,
            "YAML mapping keys must be strings",
        ));
    }
    Ok(value.to_owned())
}

fn yaml_scalar(
    path: &Path,
    marker: Marker,
    value: &str,
    style: TScalarStyle,
) -> Result<Value, Error> {
    if style != TScalarStyle::Plain {
        return Ok(Value::String(value.to_owned()));
    }
    if value.is_empty() {
        return Ok(Value::Null);
    }
    match value {
        "null" | "Null" | "NULL" | "~" => return Ok(Value::Null),
        "true" | "True" | "TRUE" => return Ok(Value::Bool(true)),
        "false" | "False" | "FALSE" => return Ok(Value::Bool(false)),
        _ => {}
    }
    if looks_yaml_number(value) {
        let parsed: Value = serde_json::from_str(value).map_err(|error| {
            yaml_error(
                path,
                marker,
                format!("unsupported or invalid plain YAML number {value:?}: {error}"),
            )
        })?;
        if let Value::Number(number) = parsed {
            return Ok(Value::Number(number));
        }
        return Err(yaml_error(
            path,
            marker,
            format!("invalid plain YAML number {value:?}"),
        ));
    }
    Ok(Value::String(value.to_owned()))
}

fn looks_yaml_number(value: &str) -> bool {
    if let Some(digits) = value.strip_prefix("0x") {
        return !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_hexdigit());
    }
    if let Some(digits) = value.strip_prefix("0o") {
        return !digits.is_empty() && digits.bytes().all(|byte| matches!(byte, b'0'..=b'7'));
    }
    let unsigned = value.strip_prefix(['+', '-']).unwrap_or(value);
    if unsigned.is_empty() {
        return false;
    }
    if matches!(unsigned, ".nan" | ".NaN" | ".NAN") {
        return value == unsigned;
    }
    if matches!(unsigned, ".inf" | ".Inf" | ".INF") {
        return true;
    }
    if unsigned.bytes().all(|byte| byte.is_ascii_digit()) {
        return true;
    }
    let mut parts = unsigned.split(['e', 'E']);
    let mantissa = parts.next().unwrap_or_default();
    let exponent = parts.next();
    if parts.next().is_some() {
        return false;
    }
    if let Some(exponent) = exponent {
        let exponent = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
        if exponent.is_empty() || !exponent.bytes().all(|byte| byte.is_ascii_digit()) {
            return false;
        }
    }
    let mut decimals = mantissa.split('.');
    let before = decimals.next().unwrap_or_default();
    let after = decimals.next();
    if decimals.next().is_some() {
        return false;
    }
    match after {
        None => {
            !before.is_empty()
                && before.bytes().all(|byte| byte.is_ascii_digit())
                && exponent.is_some()
        }
        Some(after) => {
            let before_ok = before.bytes().all(|byte| byte.is_ascii_digit());
            let after_ok = after.bytes().all(|byte| byte.is_ascii_digit());
            before_ok && after_ok && (!before.is_empty() || !after.is_empty())
        }
    }
}

fn input_error(path: &Path, message: impl std::fmt::Display) -> Error {
    Error::Invalid(format!("contract input {}: {message}", path.display()))
}

fn yaml_error(path: &Path, marker: Marker, message: impl std::fmt::Display) -> Error {
    Error::Invalid(format!(
        "contract input {}:{}:{}: {message}",
        path.display(),
        marker.line(),
        marker.col()
    ))
}

#[cfg(test)]
mod tests {
    use super::{Limits, parse_json, parse_yaml, read_contract, resolve_prospective};
    use serde_json::Value;
    use std::path::Path;

    #[cfg(unix)]
    #[test]
    fn prospective_input_resolves_dangling_links_and_rejects_loops_and_ambiguous_dot_segments() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("prospective input fixture");
        let real = temp.path().join("real");
        std::fs::create_dir(&real).expect("create real target parent");
        let target = real.canonicalize().unwrap().join("missing").join("page.md");
        let alias = temp.path().join("alias");
        symlink(real.join("missing"), &alias).expect("create dangling directory alias");

        let resolved = resolve_prospective(&alias.join("page.md"))
            .expect("ordinary input resolver follows a dangling symlink prospectively");
        assert_eq!(resolved, target);
        std::fs::create_dir(real.join("missing")).expect("create missing target directory");
        std::fs::write(&target, b"recovered").expect("create missing target file");
        assert_eq!(resolve_prospective(&alias.join("page.md")).unwrap(), target);

        let loop_a = temp.path().join("loop-a");
        let loop_b = temp.path().join("loop-b");
        symlink(&loop_b, &loop_a).expect("create first loop link");
        symlink(&loop_a, &loop_b).expect("create second loop link");
        assert!(resolve_prospective(&loop_a.join("page.md")).is_err());

        let ambiguous = temp.path().join("absent").join("..").join("sibling.md");
        let error =
            resolve_prospective(&ambiguous).expect_err("missing parent dot segment is ambiguous");
        assert!(error.to_string().contains("dot segment"), "{error}");
    }

    #[test]
    fn prospective_input_resolves_existing_work_parent_dot_segment() {
        let temp = tempfile::tempdir().expect("prospective input dot fixture");
        let work = temp.path().join("work");
        std::fs::create_dir(&work).expect("create existing work directory");
        let config = temp.path().join("config.json");
        std::fs::write(&config, b"{}").expect("write config");
        let raw = work.join("..").join("config.json");
        assert_eq!(
            resolve_prospective(&raw).unwrap(),
            config.canonicalize().unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn contract_reader_rejects_fifo_before_opening_it() {
        let temp = tempfile::tempdir().expect("contract FIFO fixture");
        let fifo = temp.path().join("contract.json");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("run host mkfifo utility");
        assert!(status.success(), "create actual FIFO contract");
        let error = read_contract(&fifo).expect_err("FIFO is not a regular contract file");
        assert!(error.to_string().contains("regular file"));
    }

    #[test]
    fn ordered_yaml_retains_strings_and_exact_large_numbers() {
        let value = parse_yaml(
            Path::new("x.yaml"),
            br#"first: 123456789012345678901234567890.123456789
timestamp: 2025-11-05T12:00:00Z
flag: yes
version: 3.1.1
folded: >-
  hello
  world
"#,
            Limits {
                bytes: 1024,
                depth: 8,
                nodes: 20,
                scalar_bytes: 100,
            },
        )
        .expect("valid YAML subset");
        let keys: Vec<_> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["first", "timestamp", "flag", "version", "folded"]);
        assert_eq!(
            value["first"].as_number().unwrap().to_string(),
            "123456789012345678901234567890.123456789"
        );
        assert_eq!(value["timestamp"], "2025-11-05T12:00:00Z");
        assert_eq!(value["flag"], "yes");
        assert_eq!(value["version"], "3.1.1");
        assert_eq!(value["folded"], "hello world");
    }

    #[test]
    fn ordered_json_rejects_duplicate_keys_and_preserves_number_value() {
        let duplicate = parse_json(
            Path::new("x.json"),
            br#"{"a":1,"\u0061":2}"#,
            Limits {
                bytes: 128,
                depth: 8,
                nodes: 20,
                scalar_bytes: 32,
            },
        )
        .unwrap_err();
        assert!(duplicate.to_string().contains("duplicate object key"));
        let value = parse_json(
            Path::new("x.json"),
            br#"{"z":-0,"a":1e+09}"#,
            Limits {
                bytes: 128,
                depth: 8,
                nodes: 20,
                scalar_bytes: 32,
            },
        )
        .expect("valid JSON");
        assert_eq!(
            value
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["z", "a"]
        );
        assert_eq!(value["z"].as_number().unwrap().to_string(), "-0");
        assert_eq!(value["a"].as_number().unwrap().to_string(), "1e+09");
    }

    #[test]
    fn yaml_rejects_duplicate_nonstring_and_tagged_values() {
        let limits = Limits {
            bytes: 128,
            depth: 8,
            nodes: 20,
            scalar_bytes: 32,
        };
        for source in [
            "a: 1\na: 2\n",
            "1: value\n",
            "a: !custom value\n",
            "a: &x value\n",
            "a: *x\n",
            "---\na: 1\n---\nb: 2\n",
        ] {
            assert!(
                parse_yaml(Path::new("x.yaml"), source.as_bytes(), limits).is_err(),
                "{source}"
            );
        }
    }

    #[test]
    fn yaml_plain_scalars_follow_the_declared_core_numeric_subset() {
        let limits = Limits {
            bytes: 1024,
            depth: 8,
            nodes: 40,
            scalar_bytes: 128,
        };
        let strings = parse_yaml(Path::new("x.yaml"), b"empty:\nunderscore: 1_000\nbinary: 0b10\nbad_octal: 0o9\nupper_hex: 0XFF\nsigned_hex: -0xFF\nsigned_octal: +0o77\nexponent: 1e\nrange: 1-2\nversion: 3.1.1\ntimestamp: 2025-11-05T12:00:00Z\n", limits).expect("non-core number spellings remain strings");
        assert_eq!(strings["empty"], Value::Null);
        for key in [
            "underscore",
            "binary",
            "bad_octal",
            "upper_hex",
            "signed_hex",
            "signed_octal",
            "exponent",
            "range",
            "version",
            "timestamp",
        ] {
            assert!(strings[key].is_string(), "{key}");
        }
        for number in ["0xFF", "0o77", "+5", ".5", "5.", ".nan", "-.Inf", "01"] {
            let source = format!("value: {number}\n");
            assert!(
                parse_yaml(Path::new("x.yaml"), source.as_bytes(), limits).is_err(),
                "{number}"
            );
        }
    }

    #[test]
    fn yaml_enforces_each_injected_bound() {
        assert!(
            parse_yaml(
                Path::new("x.yaml"),
                b"a: [1, 2]\n",
                Limits {
                    bytes: 4,
                    depth: 8,
                    nodes: 20,
                    scalar_bytes: 8
                }
            )
            .is_err()
        );
        assert!(
            parse_yaml(
                Path::new("x.yaml"),
                b"a: [[1]]\n",
                Limits {
                    bytes: 128,
                    depth: 1,
                    nodes: 20,
                    scalar_bytes: 8
                }
            )
            .is_err()
        );
        assert!(
            parse_yaml(
                Path::new("x.yaml"),
                b"a: [1, 2]\n",
                Limits {
                    bytes: 128,
                    depth: 8,
                    nodes: 3,
                    scalar_bytes: 8
                }
            )
            .is_err()
        );
        assert!(
            parse_yaml(
                Path::new("x.yaml"),
                b"a: long\n",
                Limits {
                    bytes: 128,
                    depth: 8,
                    nodes: 20,
                    scalar_bytes: 3
                }
            )
            .is_err()
        );
    }

    #[test]
    fn ordered_json_preserves_literal_reserved_key_and_exact_number() {
        let source = br#"{"opaque":{"$serde_json::private::Number":"123"},"precise":123456789012345678901234567890.123456789}"#;
        let value = parse_json(
            Path::new("x.json"),
            source,
            Limits {
                bytes: 1024,
                depth: 8,
                nodes: 20,
                scalar_bytes: 128,
            },
        )
        .expect("valid JSON");
        assert_eq!(value["opaque"]["$serde_json::private::Number"], "123");
        assert_eq!(
            value["precise"].as_number().unwrap().to_string(),
            "123456789012345678901234567890.123456789"
        );
    }
}
