use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::config::{check_output, validate_base_path};
use crate::{Error, GenerationOptions, GenerationReport, ShowcaseOptions, generate_with_options};

/// Inputs for a complete source-generation and site build.
#[derive(Debug, Clone)]
pub struct BuildOptions {
    /// JSON site configuration, resolved from the caller's working directory.
    pub config: PathBuf,
    /// Absent or empty output root owned by this build.
    pub output: PathBuf,
    /// Normalized URL prefix, such as `/docs`, or empty for a root build.
    pub base_path: String,
    /// Optional Cobalt executable or PATH-resolved command name. An empty path
    /// selects the bundled engine when the `bundled-build` feature is enabled,
    /// or the `cobalt` command on `PATH` otherwise.
    pub cobalt: PathBuf,
    /// Optional Pagefind executable or PATH-resolved command name. An empty
    /// path selects the bundled engine when the `bundled-build` feature is
    /// enabled, or the `pagefind` command on `PATH` otherwise.
    pub pagefind: PathBuf,
}

impl BuildOptions {
    /// Construct build inputs using the default build engines.
    ///
    /// With the default `bundled-build` feature, the build engines run as
    /// libraries. Without that feature, the `cobalt` and `pagefind` commands
    /// are resolved through `PATH`. Set either public path field to a nonempty
    /// executable path or command name to explicitly select that external
    /// tool. Empty paths are used as the default sentinel to preserve the
    /// published `PathBuf` field types and struct-literal shape.
    pub fn new(config: impl Into<PathBuf>, output: impl Into<PathBuf>) -> Self {
        Self {
            config: config.into(),
            output: output.into(),
            base_path: String::new(),
            cobalt: PathBuf::new(),
            pagefind: PathBuf::new(),
        }
    }
}

/// Locations and generation counts for a completed site build.
#[derive(Debug, Clone)]
pub struct BuildReport {
    /// Counts and non-fatal documentation diagnostics.
    pub generation: GenerationReport,
    /// Generated Markdown, layouts and configuration.
    pub source_dir: PathBuf,
    /// Static server root, before any URL prefix subdirectory.
    pub site_root: PathBuf,
    /// Directory containing the served pages and Pagefind bundle.
    pub served_dir: PathBuf,
}

/// Generate Cobalt source, then build and index it with bundled or external engines.
///
/// Explicit external tools are version-checked before generation writes
/// anything. The output root must be absent or an empty real directory. A later
/// Cobalt or Pagefind failure can leave partial generated output; this function
/// does not roll it back or delete caller data.
pub fn build(options: &BuildOptions) -> Result<BuildReport, Error> {
    build_with_options(options, &GenerationOptions::default())
}

/// Generate, build, and index a site with an opt-in showcase context.
pub fn build_with_showcase(
    options: &BuildOptions,
    showcase: &ShowcaseOptions,
) -> Result<BuildReport, Error> {
    build_with_options(
        options,
        &GenerationOptions::default().with_showcase(showcase.clone()),
    )
}

/// Generate, build, and index a site with reusable generation options.
///
/// The optional presentation override has the same precedence as
/// [`crate::generate_with_options`]; showcase context composes with it.
///
/// # Errors
/// Returns [`Error`] when inputs, theme selection, output state or engine
/// execution is invalid. Validation and external tool-version failures occur
/// before source generation; later engine failures may leave partial output.
pub fn build_with_options(
    options: &BuildOptions,
    generation_options: &GenerationOptions,
) -> Result<BuildReport, Error> {
    validate_base_path(&options.base_path)?;
    check_output(&options.output)?;
    let caller_dir = std::env::current_dir().map_err(|source| Error::NativeSpawn {
        program: "current directory".to_owned(),
        stage: "resolve build paths",
        source,
    })?;
    let build_root = absolute_path(&caller_dir, &options.output);
    let source_dir = build_root.join("source");
    let site_root = build_root.join("site");
    let served_dir = if options.base_path.is_empty() {
        site_root.clone()
    } else {
        site_root.join(options.base_path.trim_start_matches('/'))
    };

    let cobalt = selected_program(&options.cobalt, "cobalt")
        .map(|program| resolve_program(&caller_dir, &program, "Cobalt version"))
        .transpose()?;
    let pagefind = selected_program(&options.pagefind, "pagefind")
        .map(|program| resolve_program(&caller_dir, &program, "Pagefind version"))
        .transpose()?;
    if let Some(program) = &cobalt {
        verify_version(program, "cobalt-bin 0.20.4", "Cobalt version")?;
    }
    if let Some(program) = &pagefind {
        verify_version(program, "pagefind 1.5.2", "Pagefind version")?;
    }

    #[cfg(feature = "bundled-build")]
    let pagefind_path = if pagefind.is_none() {
        Some(crate::bundled_build::pagefind_path(&served_dir)?)
    } else {
        None
    };

    let generation = generate_with_options(
        &options.config,
        &source_dir,
        &options.base_path,
        generation_options,
    )?;
    if let Some(program) = cobalt {
        run_native(
            &program,
            "Cobalt build",
            &source_dir,
            &["build", "--config", "_cobalt.yml", "--destination"],
            Some(&served_dir),
        )?;
    } else {
        #[cfg(feature = "bundled-build")]
        crate::bundled_build::build_cobalt(&source_dir.join("_cobalt.yml"), &served_dir)?;
        #[cfg(not(feature = "bundled-build"))]
        return Err(Error::Invalid(
            "bundled Cobalt is unavailable without the bundled-build feature".to_owned(),
        ));
    }
    if let Some(program) = pagefind {
        run_native(
            &program,
            "Pagefind index",
            &caller_dir,
            &["--site"],
            Some(&served_dir),
        )?;
    } else {
        #[cfg(feature = "bundled-build")]
        crate::bundled_build::build_pagefind(
            pagefind_path.ok_or_else(|| {
                Error::Invalid("bundled Pagefind path was not validated".to_owned())
            })?,
            &served_dir.join("pagefind"),
        )?;
        #[cfg(not(feature = "bundled-build"))]
        return Err(Error::Invalid(
            "bundled Pagefind is unavailable without the bundled-build feature".to_owned(),
        ));
    }

    Ok(BuildReport {
        generation,
        source_dir,
        site_root,
        served_dir,
    })
}

fn selected_program(program: &Path, _default_name: &str) -> Option<PathBuf> {
    if program.as_os_str().is_empty() {
        #[cfg(feature = "bundled-build")]
        {
            None
        }
        #[cfg(not(feature = "bundled-build"))]
        {
            Some(PathBuf::from(_default_name))
        }
    } else {
        Some(program.to_path_buf())
    }
}

fn absolute_path(caller_dir: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        caller_dir.join(path)
    }
}

fn resolve_program(
    caller_dir: &Path,
    program: &Path,
    stage: &'static str,
) -> Result<PathBuf, Error> {
    let is_path = program.is_absolute() || program.components().count() > 1;
    if !is_path {
        return Ok(program.to_path_buf());
    }
    let path = absolute_path(caller_dir, program);
    path.canonicalize().map_err(|source| Error::NativeSpawn {
        program: program.display().to_string(),
        stage,
        source,
    })
}

fn verify_version(
    program: &Path,
    expected: &'static str,
    stage: &'static str,
) -> Result<(), Error> {
    let output = Command::new(program)
        .arg("--version")
        .output()
        .map_err(|source| Error::NativeSpawn {
            program: program.display().to_string(),
            stage,
            source,
        })?;
    ensure_success(program, stage, &output)?;
    let actual = output_text(&output);
    if actual.trim() != expected {
        return Err(Error::NativeVersion {
            program: program.display().to_string(),
            stage,
            expected,
            actual,
        });
    }
    Ok(())
}

fn run_native(
    program: &Path,
    stage: &'static str,
    current_dir: &Path,
    leading_args: &[&str],
    final_path: Option<&Path>,
) -> Result<(), Error> {
    let mut command = Command::new(program);
    command.args(leading_args).current_dir(current_dir);
    if let Some(path) = final_path {
        command.arg(path);
    }
    let output = command.output().map_err(|source| Error::NativeSpawn {
        program: program.display().to_string(),
        stage,
        source,
    })?;
    ensure_success(program, stage, &output)
}

fn ensure_success(program: &Path, stage: &'static str, output: &Output) -> Result<(), Error> {
    if output.status.success() {
        return Ok(());
    }
    Err(Error::NativeStatus {
        program: program.display().to_string(),
        stage,
        status: output.status.code().map_or_else(
            || "terminated by signal".to_owned(),
            |code| code.to_string(),
        ),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    })
}

fn output_text(output: &Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if stdout.is_empty() {
        String::from_utf8_lossy(&output.stderr).trim().to_owned()
    } else {
        stdout
    }
}

#[cfg(test)]
mod tests {
    use super::{resolve_program, run_native, verify_version};
    use crate::Error;
    use std::path::PathBuf;

    #[test]
    fn actual_cobalt_nonzero_exit_is_reported_as_native_status() {
        let temp = tempfile::tempdir().expect("temporary Cobalt working directory");
        let caller_dir = std::env::current_dir().expect("caller directory");
        let configured = std::env::var_os("COBALT")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("cobalt"));
        let cobalt = resolve_program(&caller_dir, &configured, "Cobalt version")
            .expect("actual installed Cobalt executable");
        verify_version(&cobalt, "cobalt-bin 0.20.4", "Cobalt version")
            .expect("supported actual Cobalt version");

        let error = run_native(
            &cobalt,
            "Cobalt missing-config control",
            temp.path(),
            &["build", "--config", "missing-config.yml"],
            None,
        )
        .expect_err("real Cobalt rejects its missing config");
        match error {
            Error::NativeStatus {
                stage,
                status,
                stderr,
                ..
            } => {
                assert_eq!(stage, "Cobalt missing-config control");
                assert_ne!(status, "0");
                assert!(!stderr.is_empty());
            }
            other => panic!("expected typed native status error, got {other:?}"),
        }
    }
}
