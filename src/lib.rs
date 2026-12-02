//! Generate deterministic Cobalt source pages from OpenAPI documents and Markdown.

mod build;
#[cfg(feature = "bundled-build")]
mod bundled_build;
mod config;
mod error;
mod examples;
mod icons;
mod input;
mod markdown;
mod openapi;
mod render;
mod schema_reading;
mod schema_resources;
#[cfg(feature = "live-preview")]
mod serve;
mod showcase;
mod showcase_build;
mod theme;

pub use build::{BuildOptions, BuildReport, build, build_with_options, build_with_showcase};
pub use error::Error;
#[cfg(feature = "live-preview")]
pub use serve::{PreviewControl, PreviewEvent, ServeOptions, serve};
pub use showcase::ShowcaseOptions;
pub use showcase_build::{
    ShowcaseBuildOptions, ShowcaseBuildReport, ShowcaseSiteBuildReport, build_showcase,
};
pub use theme::ThemePresentation;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use config::{
    AuthoredPage, Config, DescriptionMode, ReferenceLayout, check_output, validate_base_path,
    validate_route,
};
use openapi::{Contract, ensure_unique_operations};
use render::{
    RenderContext, generated_source_file, navigation_data, reference_sidebar_data, render_contract,
    render_document_page, render_indexes, render_navigation, render_page, route_target,
    section_data, sidebar_data,
};
use serde::Serialize;

/// Additional generation behavior that can be reused across related builds.
///
/// Its fields are private so new orthogonal options can be added without
/// changing the public shape of [`BuildOptions`].
#[derive(Debug, Clone, Default)]
pub struct GenerationOptions {
    theme_mode: Option<ThemePresentation>,
    showcase: Option<ShowcaseOptions>,
    showcase_expected_sites: Option<Vec<String>>,
    protected_inputs: Option<input::ProtectedInputPolicy>,
    showcase_plan: Option<std::sync::Arc<showcase::ShowcasePlan>>,
}

impl GenerationOptions {
    pub(crate) fn with_protected_inputs(mut self, policy: input::ProtectedInputPolicy) -> Self {
        self.protected_inputs = Some(policy);
        self
    }

    #[cfg(feature = "live-preview")]
    pub(crate) fn preview_showcase(&self) -> Option<&ShowcaseOptions> {
        self.showcase.as_ref()
    }

    pub(crate) fn showcase_selection(&self) -> Option<&ShowcaseOptions> {
        self.showcase.as_ref()
    }

    pub(crate) fn expected_showcase_sites(&self) -> Option<&[String]> {
        self.showcase_expected_sites.as_deref()
    }

    pub(crate) fn with_showcase_plan(
        mut self,
        showcase: ShowcaseOptions,
        plan: std::sync::Arc<showcase::ShowcasePlan>,
    ) -> Self {
        self.showcase = Some(showcase);
        self.showcase_plan = Some(plan);
        self
    }

    #[cfg(feature = "live-preview")]
    pub(crate) fn without_showcase(mut self) -> Self {
        self.showcase = None;
        self.showcase_plan = None;
        self
    }

    /// Override the presentation declared in the configuration.
    ///
    /// ```
    /// use akibiyori::{GenerationOptions, ThemePresentation};
    ///
    /// let options = GenerationOptions::default()
    ///     .with_theme_mode(ThemePresentation::Demo);
    /// ```
    pub fn with_theme_mode(mut self, mode: ThemePresentation) -> Self {
        self.theme_mode = Some(mode);
        self
    }

    /// Add the existing owner-validated showcase context.
    ///
    /// ```
    /// use akibiyori::{GenerationOptions, ShowcaseOptions};
    /// use std::path::PathBuf;
    ///
    /// let options = GenerationOptions::default().with_showcase(ShowcaseOptions {
    ///     manifest: PathBuf::from("akibiyori-showcase.json"),
    ///     site: "observatory".to_owned(),
    /// });
    /// ```
    pub fn with_showcase(mut self, showcase: ShowcaseOptions) -> Self {
        self.showcase = Some(showcase);
        self.showcase_plan = None;
        self
    }

    /// Require the showcase manifest to contain exactly these site IDs.
    ///
    /// The constraint is checked when generation or a build runs. It requires
    /// showcase context, at least one ID, no duplicates, and exact equality with
    /// the site IDs declared by the showcase manifest.
    pub fn with_showcase_expected_sites(mut self, sites: Vec<String>) -> Self {
        self.showcase_expected_sites = Some(sites);
        self
    }
}

/// Summary of a completed generation run.
#[derive(Debug, Clone, Serialize)]
pub struct GenerationReport {
    /// Number of authored pages copied into the output source tree.
    pub authored_pages: usize,
    /// Number of generated operation reference pages.
    pub operation_pages: usize,
    /// Number of generated named schema pages.
    pub model_pages: usize,
    /// Non-fatal presentation limitations. Raw contract JSON remains visible.
    pub diagnostics: Vec<Diagnostic>,
}

/// A visible limitation recorded during structural rendering.
#[derive(Debug, Clone, Serialize)]
pub struct Diagnostic {
    /// Contract identifier that owns the feature.
    pub contract: String,
    /// JSON pointer to the original contract element.
    pub pointer: String,
    /// Explanation of the display limitation.
    pub message: String,
}

struct PendingFile {
    path: PathBuf,
    contents: Vec<u8>,
}

const NOTICE_DIRECTORY: &str = "licenses/akibiyori";
const BUILT_IN_NOTICES: &[(&str, &[u8])] = &[
    ("LICENSE.txt", include_bytes!("../LICENSE")),
    (
        "THIRD_PARTY_NOTICES.txt",
        include_bytes!("../THIRD_PARTY_NOTICES.md"),
    ),
    (
        "examples/kubernetes-upstream-LICENSE.txt",
        include_bytes!("../examples/kubernetes/upstream/LICENSE"),
    ),
    (
        "examples/petstore-LICENSE.txt",
        include_bytes!("../examples/petstore/LICENSE"),
    ),
    (
        "vendor/ammonia-Apache-2.0.txt",
        include_bytes!("../theme/vendor/licenses/ammonia-Apache-2.0.txt"),
    ),
    (
        "vendor/ammonia-MIT.txt",
        include_bytes!("../theme/vendor/licenses/ammonia-MIT.txt"),
    ),
    (
        "vendor/fumadocs-MIT.txt",
        include_bytes!("../theme/vendor/licenses/fumadocs-MIT.txt"),
    ),
    (
        "vendor/fumadocs-typography-MIT.txt",
        include_bytes!("../theme/vendor/licenses/fumadocs-typography-MIT.txt"),
    ),
    (
        "vendor/geist-OFL.txt",
        include_bytes!("../theme/vendor/licenses/geist-OFL.txt"),
    ),
    (
        "vendor/jetbrains-mono-OFL.txt",
        include_bytes!("../theme/vendor/licenses/jetbrains-mono-OFL.txt"),
    ),
    (
        "vendor/lucide-dual-license.txt",
        include_bytes!("../theme/vendor/licenses/lucide-dual-license.txt"),
    ),
    (
        "vendor/pulldown-cmark-MIT.txt",
        include_bytes!("../theme/vendor/licenses/pulldown-cmark-MIT.txt"),
    ),
    (
        "vendor/rehype-code-MIT.txt",
        include_bytes!("../theme/vendor/licenses/rehype-code-MIT.txt"),
    ),
    (
        "vendor/scalar-MIT.txt",
        include_bytes!("../theme/vendor/licenses/scalar-MIT.txt"),
    ),
    (
        "vendor/syntect-MIT.txt",
        include_bytes!("../theme/vendor/licenses/syntect-MIT.txt"),
    ),
    (
        "vendor/tailwindcss-animate-MIT.txt",
        include_bytes!("../theme/vendor/licenses/tailwindcss-animate-MIT.txt"),
    ),
    (
        "pacific/haleiki-MIT.txt",
        include_bytes!("../theme/profiles/pacific/licenses/haleiki-MIT.txt"),
    ),
    (
        "pacific/ibm-plex-mono-OFL.txt",
        include_bytes!("../theme/profiles/pacific/licenses/ibm-plex-mono-OFL.txt"),
    ),
    (
        "pacific/newsreader-OFL.txt",
        include_bytes!("../theme/profiles/pacific/licenses/newsreader-OFL.txt"),
    ),
    (
        "pacific/red-hat-display-OFL.txt",
        include_bytes!("../theme/profiles/pacific/licenses/red-hat-display-OFL.txt"),
    ),
    (
        "vendor/pagefind-MIT.txt",
        include_bytes!("../theme/vendor/licenses/pagefind-MIT.txt"),
    ),
    (
        "vendor/svelte-MIT.txt",
        include_bytes!("../theme/vendor/licenses/svelte-MIT.txt"),
    ),
    (
        "vendor/bcp-47-MIT.txt",
        include_bytes!("../theme/vendor/licenses/bcp-47-MIT.txt"),
    ),
    (
        "vendor/is-alphabetical-MIT.txt",
        include_bytes!("../theme/vendor/licenses/is-alphabetical-MIT.txt"),
    ),
    (
        "vendor/is-alphanumerical-MIT.txt",
        include_bytes!("../theme/vendor/licenses/is-alphanumerical-MIT.txt"),
    ),
    (
        "vendor/is-decimal-MIT.txt",
        include_bytes!("../theme/vendor/licenses/is-decimal-MIT.txt"),
    ),
    (
        "vendor/adequate-little-templates-MIT.txt",
        include_bytes!("../theme/vendor/licenses/adequate-little-templates-MIT.txt"),
    ),
    (
        "vendor/mark.js-MIT.txt",
        include_bytes!("../theme/vendor/licenses/mark.js-MIT.txt"),
    ),
];

/// Generate a deterministic Cobalt source tree from a strict JSON config.
///
/// The output must be absent or an empty real directory. All inputs are parsed,
/// validated, and rendered before the first output write. Input and validation
/// failures therefore leave the output absent or unchanged. A filesystem error
/// during writing can leave a partial output tree.
///
/// # Errors
/// Returns [`Error`] for malformed input, unsupported references, unsafe routes,
/// collisions, invalid output state, or filesystem failures.
pub fn generate(
    config_path: &Path,
    output: &Path,
    base_path: &str,
) -> Result<GenerationReport, Error> {
    generate_with_options(
        config_path,
        output,
        base_path,
        &GenerationOptions::default(),
    )
}

/// Generate a Cobalt source tree with an opt-in, owner-validated showcase context.
///
/// The manifest and all named owner configs are validated before output writes.
pub fn generate_with_showcase(
    config_path: &Path,
    output: &Path,
    base_path: &str,
    showcase: &ShowcaseOptions,
) -> Result<GenerationReport, Error> {
    generate_with_options(
        config_path,
        output,
        base_path,
        &GenerationOptions::default().with_showcase(showcase.clone()),
    )
}

/// Generate a Cobalt source tree with reusable presentation and showcase options.
///
/// A `theme_mode` option overrides `theme.presentation`; without an override,
/// the configuration controls whether the output contains the deploy pair or
/// the complete named demo catalog. All configuration and catalog validation
/// occurs before output writes.
///
/// # Errors
/// Returns [`Error`] for invalid configuration, theme selection, input data,
/// output state, collisions, or filesystem failures. Validation errors leave
/// the output absent or unchanged; write-time errors may leave partial output.
pub fn generate_with_options(
    config_path: &Path,
    output: &Path,
    base_path: &str,
    options: &GenerationOptions,
) -> Result<GenerationReport, Error> {
    generate_internal(config_path, output, base_path, options)
}

fn generate_internal(
    config_path: &Path,
    output: &Path,
    base_path: &str,
    options: &GenerationOptions,
) -> Result<GenerationReport, Error> {
    validate_base_path(base_path)?;
    check_output(output)?;
    if options.showcase_expected_sites.is_some() && options.showcase.is_none() {
        return Err(Error::Invalid(
            "showcase expected-site set requires a showcase context".to_owned(),
        ));
    }
    if let Some(policy) = &options.protected_inputs {
        policy.check_config_path(config_path)?;
    }
    let (config, config_root) = match options.protected_inputs.as_ref() {
        Some(policy) => Config::load_with_policy(config_path, Some(policy))?,
        None => Config::load(config_path)?,
    };
    let showcase_context = match options.showcase.as_ref() {
        Some(showcase) => Some(match &options.showcase_plan {
            Some(plan) => plan.project(showcase, config_path, &config_root, base_path)?,
            None => showcase::load_and_project(
                showcase,
                config_path,
                &config_root,
                base_path,
                options.showcase_expected_sites.as_deref(),
                options.protected_inputs.as_ref(),
            )?,
        }),
        None => None,
    };
    let central_theme = showcase_context
        .as_ref()
        .and_then(|context| context.theme.as_deref());
    let selected_theme = central_theme.unwrap_or(&config.theme);
    let theme_root = showcase_context
        .as_ref()
        .filter(|context| context.theme.is_some())
        .map_or(config_root.as_path(), |context| {
            context.theme_root.as_path()
        });
    let theme_key = showcase_context.as_ref().and_then(|context| {
        context.theme_key_scope.as_deref().map(|scope| {
            format!(
                "akibiyori:theme:v1:showcase:{scope}:{}",
                if context.composition_root.is_empty() {
                    "/"
                } else {
                    context.composition_root.as_str()
                }
            )
        })
    });
    let theme = match options.protected_inputs.as_ref() {
        Some(policy) => selected_theme.resolve_with_policy(
            theme_root,
            base_path,
            options.theme_mode,
            theme_key.as_deref(),
            Some(policy),
        )?,
        None => selected_theme.resolve(
            theme_root,
            base_path,
            options.theme_mode,
            theme_key.as_deref(),
        )?,
    };
    let theme_data = theme.data_json()?;
    let brand_icon = config
        .brand_icon
        .as_deref()
        .map(|path| read_brand_icon(&config_root, path, options.protected_inputs.as_ref()))
        .transpose()?;
    let contracts = config
        .contracts
        .iter()
        .map(|contract| {
            if let Some(policy) = &options.protected_inputs {
                policy
                    .check_allowed(&config_root.join(&contract.path), "OpenAPI contract input")?;
            }
            Contract::load(contract, &config_root)
        })
        .collect::<Result<Vec<_>, _>>()?;
    ensure_unique_operations(&contracts)?;

    let mut files = Vec::new();
    let mut routes = BTreeSet::new();
    let description_renderer = (config.reference.descriptions == DescriptionMode::Markdown
        || config.reference.layout == ReferenceLayout::Columns)
        .then(markdown::DescriptionRenderer::new);
    let context = RenderContext {
        base_path,
        has_home: config.pages.iter().any(|page| page.route == "/"),
        sidebar_sections: &config.sidebar_sections,
        docs_home: config.documentation_home(),
        reference: config.reference,
        reference_sidebar: config.reference_sidebar.is_some(),
        markdown: description_renderer.as_ref(),
        model_field_targets: None,
    };
    for page in &config.pages {
        validate_route(&page.route)?;
        if !routes.insert(page.route.clone()) {
            return Err(Error::Invalid(format!(
                "duplicate authored route {:?}",
                page.route
            )));
        }
        let source_path = config_root.join(&page.source);
        if let Some(policy) = &options.protected_inputs {
            policy.check_allowed(&source_path, "authored Markdown input")?;
        }
        input::ensure_regular_file(&source_path, "authored Markdown input")?;
        let bytes =
            std::fs::read(&source_path).map_err(|error| Error::read(&source_path, error))?;
        let body = std::str::from_utf8(&bytes).map_err(|error| {
            Error::Invalid(format!(
                "authored page {} is not UTF-8: {error}",
                source_path.display()
            ))
        })?;
        let body = strip_frontmatter(body, &source_path)?;
        let rendered = match &page.document {
            Some(document) => {
                render_document_page(&page.title, &page.route, body, document, &context)
            }
            None => render_page(&page.title, &page.route, body, "default.liquid", &context),
        };
        files.push(PendingFile {
            path: generated_source_file(&page.route),
            contents: rendered.into_bytes(),
        });
    }

    if !routes.contains("/reference/") {
        return Err(Error::Invalid(
            "config must author the /reference/ overview route".to_owned(),
        ));
    }
    let mut operation_ids = BTreeSet::new();
    let mut model_routes = BTreeSet::new();
    let mut diagnostics = Vec::new();
    let reference_sidebar = config
        .reference_sidebar
        .as_ref()
        .map(|options| {
            let section_title = config
                .reference_section()
                .map(|section| section.label.as_str());
            reference_sidebar_data(
                &contracts,
                options,
                section_title,
                base_path,
                &mut diagnostics,
            )
        })
        .transpose()?;
    for contract in &contracts {
        for model_name in contract.schemas.keys() {
            let route = format!("/reference/models/{}/{model_name}/", contract.id);
            if !routes.insert(route.clone()) {
                return Err(Error::Invalid(format!(
                    "generated model route {route:?} collides with another page"
                )));
            }
            model_routes.insert(route);
        }
        for operation in &contract.operations {
            let route = format!("/reference/{}/", operation.id);
            if !routes.insert(route.clone()) {
                return Err(Error::Invalid(format!(
                    "generated operation route {route:?} collides with another page"
                )));
            }
            operation_ids.insert(operation.id.as_str());
        }
        render_contract(contract, &context, &mut files, &mut diagnostics)?;
    }
    for index_route in ["/reference/operations/", "/reference/models/"] {
        if !routes.insert(index_route.to_owned()) {
            return Err(Error::Invalid(format!(
                "generated index route {index_route:?} collides with another page"
            )));
        }
    }
    const SEARCH_ROUTE: &str = "/search/";
    if !routes.insert(SEARCH_ROUTE.to_owned()) {
        return Err(Error::Invalid(
            "generated search route /search/ collides with another page".to_owned(),
        ));
    }
    files.extend(render_indexes(&contracts, &context)?);
    files.push(PendingFile {
        path: generated_source_file(SEARCH_ROUTE),
        contents: render_page(
            "Search",
            SEARCH_ROUTE,
            &format!(
                "<h1>Search</h1>\n<p>Search guides and API reference pages. Select a result to open its page.</p>\n<div id=\"pagefind\" class=\"search-ui\" data-base-path=\"{}\">\n  <p role=\"status\">Loading search…</p>\n  <noscript>Search needs JavaScript. Browse <a href=\"{}\">operations</a> or <a href=\"{}\">models</a>.</noscript>\n</div>\n<p class=\"search-fallback\">Browse <a href=\"{}\">all operations</a> or <a href=\"{}\">all models</a>.</p>",
                base_path,
                context.href("/reference/operations/"),
                context.href("/reference/models/"),
                context.href("/reference/operations/"),
                context.href("/reference/models/")
            ),
            "search.liquid",
            &context,
        )
        .into_bytes(),
    });
    validate_public_targets(
        &routes,
        brand_icon.is_some(),
        config.icon_pack.as_ref(),
        &theme.public_paths,
    )?;
    for link in config
        .navigation
        .iter()
        .chain(config.sidebar_groups.iter().flat_map(|group| &group.links))
        .chain(config.sidebar_sections.iter())
    {
        if link.href.starts_with('/') && !routes.contains(&link.href) {
            return Err(Error::Invalid(format!(
                "navigation href {:?} does not match an authored or generated route",
                link.href
            )));
        }
    }
    if let Some(pack) = &config.icon_pack {
        files.extend(icons::files(
            &config_root,
            pack,
            &config.title,
            base_path,
            context.has_home,
            options.protected_inputs.as_ref(),
        )?);
    }
    files.extend(theme.files.into_iter().map(|file| PendingFile {
        path: file.path,
        contents: file.contents,
    }));
    files.push(PendingFile {
        path: PathBuf::from("_includes/icons.liquid"),
        contents: String::from_utf8_lossy(include_bytes!("../theme/_includes/icons.liquid"))
            .replace("__AKIBIYORI_BASE_PATH__", base_path)
            .into_bytes(),
    });
    let layout = String::from_utf8_lossy(include_bytes!("../theme/_layouts/default.liquid"))
        .replace("__AKIBIYORI_BASE_PATH__", base_path);
    files.push(PendingFile {
        path: PathBuf::from("_layouts/default.liquid"),
        contents: layout.into_bytes(),
    });
    files.push(PendingFile {
        path: PathBuf::from("_layouts/search.liquid"),
        contents: String::from_utf8_lossy(include_bytes!("../theme/_layouts/search.liquid"))
            .replace("__AKIBIYORI_BASE_PATH__", base_path)
            .into_bytes(),
    });
    files.push(PendingFile {
        path: PathBuf::from("css/akibiyori.css"),
        contents: include_bytes!("../theme/css/akibiyori.css").to_vec(),
    });
    files.push(PendingFile {
        path: PathBuf::from("css/fumadocs-reference.css"),
        contents: include_bytes!("../theme/vendor/fumadocs-reference.css").to_vec(),
    });
    files.push(PendingFile {
        path: PathBuf::from("css/akibiyori-tokens.css"),
        contents: include_bytes!("../theme/css/akibiyori-tokens.css").to_vec(),
    });
    files.push(PendingFile {
        path: PathBuf::from("icons/search.svg"),
        contents: include_bytes!("../theme/vendor/icons/search.svg").to_vec(),
    });
    if let Some(contents) = &brand_icon {
        files.push(PendingFile {
            path: PathBuf::from("icons/brand.png"),
            contents: contents.clone(),
        });
    }
    files.push(PendingFile {
        path: PathBuf::from("js/akibiyori-mode.js"),
        contents: include_bytes!("../theme/js/akibiyori-mode.js").to_vec(),
    });
    files.push(PendingFile {
        path: PathBuf::from("js/akibiyori-search.js"),
        contents: include_bytes!("../theme/js/akibiyori-search.js").to_vec(),
    });
    files.push(PendingFile {
        path: PathBuf::from("js/akibiyori-reading.js"),
        contents: include_bytes!("../theme/js/akibiyori-reading.js").to_vec(),
    });
    files.push(PendingFile {
        path: PathBuf::from("_cobalt.yml"),
        contents: format!("source: .\ndestination: _site\nsite:\n  title: {}\nsyntax_highlight:\n  enabled: true\n  theme: css\n", yaml_quote(&config.title)).into_bytes(),
    });
    files.push(PendingFile {
        path: PathBuf::from("_data/akibiyori_navigation.json"),
        contents: serialize_json(&navigation_data(&config.navigation, base_path))?,
    });
    let (home_href, home_label) = if let Some(section) = config.documentation_home() {
        (context.href(&section.href), section.label.as_str())
    } else if config.pages.iter().any(|page| page.route == "/") {
        (context.href("/"), "Home")
    } else {
        (context.href("/reference/"), "API reference")
    };
    files.push(PendingFile {
        path: PathBuf::from("_data/akibiyori_site.json"),
        contents: serialize_json(&serde_json::json!({
            "home_href": home_href,
            "home_label": home_label,
            "search_href": format!("{base_path}/search/"),
            "search_icon": format!("{base_path}/icons/search.svg"),
            "icon_href": brand_icon.as_ref().map(|_| format!("{base_path}/icons/brand.png")),
            "base_path": base_path,
            "icon_pack": config.icon_pack.as_ref().map(|pack| serde_json::json!({
                "theme_color": pack.theme_color,
            })),
        }))?,
    });
    files.push(PendingFile {
        path: PathBuf::from("_data/akibiyori_theme.json"),
        contents: theme_data,
    });
    files.push(PendingFile {
        path: PathBuf::from("_data/akibiyori_sidebar.json"),
        contents: serialize_json(&sidebar_data(
            &config.sidebar_groups,
            &config.navigation,
            base_path,
        ))?,
    });
    files.push(PendingFile {
        path: PathBuf::from("_data/akibiyori_sections.json"),
        contents: serialize_json(&section_data(&config.sidebar_sections, base_path))?,
    });
    if let Some(reference_sidebar) = reference_sidebar {
        files.push(PendingFile {
            path: PathBuf::from("_data/akibiyori_reference_sidebar.json"),
            contents: serialize_json(&reference_sidebar)?,
        });
    }
    if let Some(showcase) = showcase_context {
        files.push(PendingFile {
            path: PathBuf::from("_data/akibiyori_showcase.json"),
            contents: serialize_json(&showcase.data)?,
        });
    }
    files.push(PendingFile {
        path: PathBuf::from("_data/akibiyori-diagnostics.json"),
        contents: serialize_json(&diagnostics)?,
    });
    files.push(PendingFile {
        path: PathBuf::from("_data/akibiyori-manifest.json"),
        contents: serialize_json(&route_manifest(&contracts, &config.pages, &context))?,
    });
    let navigation = render_navigation();
    files.push(PendingFile {
        path: PathBuf::from("_includes/navigation.liquid"),
        contents: navigation.into_bytes(),
    });
    files.extend(BUILT_IN_NOTICES.iter().map(|(path, contents)| PendingFile {
        path: PathBuf::from(NOTICE_DIRECTORY).join(path),
        contents: contents.to_vec(),
    }));
    validate_file_tree(&files)?;

    let report = GenerationReport {
        authored_pages: config.pages.len(),
        operation_pages: operation_ids.len(),
        model_pages: model_routes.len(),
        diagnostics,
    };
    write_all(output, &files)?;
    Ok(report)
}

#[derive(Serialize)]
struct Manifest<'a> {
    authored_routes: Vec<&'a str>,
    operation_routes: BTreeMap<&'a str, String>,
    model_routes: BTreeMap<String, String>,
    content_source_files: BTreeMap<String, String>,
    contract_sources: BTreeMap<&'a str, &'a str>,
}

fn route_manifest<'a>(
    contracts: &'a [Contract],
    pages: &'a [AuthoredPage],
    context: &RenderContext<'_>,
) -> Manifest<'a> {
    let mut operations = BTreeMap::new();
    let mut models = BTreeMap::new();
    let mut content_source_files = BTreeMap::new();
    let mut sources = BTreeMap::new();
    for page in pages {
        content_source_files.insert(
            page.route.clone(),
            generated_source_file(&page.route).display().to_string(),
        );
    }
    for contract in contracts {
        sources.insert(contract.id.as_str(), contract.source.as_str());
        for operation in &contract.operations {
            let route = format!("/reference/{}/", operation.id);
            operations.insert(operation.id.as_str(), context.href(&route));
            content_source_files.insert(
                route.clone(),
                generated_source_file(&route).display().to_string(),
            );
        }
        for name in contract.schemas.keys() {
            let key = format!("{}:{name}", contract.id);
            let route = format!("/reference/models/{}/{name}/", contract.id);
            models.insert(key.clone(), context.href(&route));
            content_source_files.insert(
                route.clone(),
                generated_source_file(&route).display().to_string(),
            );
        }
    }
    for route in ["/reference/operations/", "/reference/models/"] {
        content_source_files.insert(
            route.to_owned(),
            generated_source_file(route).display().to_string(),
        );
    }
    content_source_files.insert(
        "/search/".to_owned(),
        generated_source_file("/search/").display().to_string(),
    );
    Manifest {
        authored_routes: pages.iter().map(|page| page.route.as_str()).collect(),
        operation_routes: operations,
        model_routes: models,
        content_source_files,
        contract_sources: sources,
    }
}

fn strip_frontmatter<'a>(body: &'a str, path: &Path) -> Result<&'a str, Error> {
    let Some(first_line_end) = body.find('\n') else {
        if body.trim_end_matches('\r') == "---" {
            return Err(Error::Invalid(format!(
                "authored page {} has unterminated leading frontmatter",
                path.display()
            )));
        }
        return Ok(body);
    };
    let (first_line, rest_with_line) = body.split_at(first_line_end);
    if first_line.trim_end_matches('\r') != "---" {
        return Ok(body);
    }
    let rest = &rest_with_line[1..];
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        offset += line.len();
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return Ok(&rest[offset..]);
        }
    }
    Err(Error::Invalid(format!(
        "authored page {} has unterminated leading frontmatter",
        path.display()
    )))
}

fn read_brand_icon(
    root: &Path,
    relative: &Path,
    policy: Option<&input::ProtectedInputPolicy>,
) -> Result<Vec<u8>, Error> {
    let contents = match policy {
        Some(policy) => read_icon_input_with_policy(root, relative, "brand icon", Some(policy))?,
        None => read_icon_input(root, relative, "brand icon")?,
    };
    if !contents.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(Error::Invalid(
            "brand icon input must have the PNG signature".to_owned(),
        ));
    }
    Ok(contents)
}

fn read_icon_input(root: &Path, relative: &Path, label: &str) -> Result<Vec<u8>, Error> {
    read_icon_input_with_policy(root, relative, label, None)
}

pub(crate) fn read_icon_input_with_policy(
    root: &Path,
    relative: &Path,
    label: &str,
    policy: Option<&input::ProtectedInputPolicy>,
) -> Result<Vec<u8>, Error> {
    if let Some(policy) = policy {
        policy.check_confined(root, relative, label)?;
    }
    let root = if root.as_os_str().is_empty() {
        Path::new(".")
    } else {
        root
    };
    let canonical_root = root
        .canonicalize()
        .map_err(|error| Error::read(root, error))?;
    let mut path = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(Error::Invalid(format!(
                "{label} path must be a relative path without dot segments"
            )));
        };
        path.push(name);
        let metadata =
            std::fs::symlink_metadata(&path).map_err(|error| Error::read(&path, error))?;
        if metadata.file_type().is_symlink() {
            return Err(Error::Invalid(format!(
                "{label} path must not traverse symbolic links"
            )));
        }
    }
    let canonical_path = path
        .canonicalize()
        .map_err(|error| Error::read(&path, error))?;
    if !canonical_path.starts_with(&canonical_root) {
        return Err(Error::Invalid(format!(
            "{label} path must remain within the configuration directory"
        )));
    }
    if !canonical_path.is_file() {
        return Err(Error::Invalid(format!(
            "{label} input must be a regular file"
        )));
    }
    let contents =
        std::fs::read(&canonical_path).map_err(|error| Error::read(&canonical_path, error))?;
    Ok(contents)
}

fn validate_public_targets(
    routes: &BTreeSet<String>,
    has_brand_icon: bool,
    icon_pack: Option<&config::IconPack>,
    theme_paths: &[String],
) -> Result<(), Error> {
    let mut targets = BTreeMap::<String, String>::new();
    for route in routes {
        let target = route_target(route);
        let folded = target.to_ascii_lowercase();
        if let Some(previous) = targets.insert(folded, route.clone()) {
            return Err(Error::Invalid(format!(
                "portable public route collision between {previous:?} and {route:?}"
            )));
        }
    }
    let mut assets = vec![
        ("css/akibiyori.css", "/css/akibiyori.css asset"),
        (
            "css/fumadocs-reference.css",
            "/css/fumadocs-reference.css asset",
        ),
        (
            "css/akibiyori-tokens.css",
            "/css/akibiyori-tokens.css asset",
        ),
        ("js/akibiyori-mode.js", "/js/akibiyori-mode.js asset"),
        ("js/akibiyori-search.js", "/js/akibiyori-search.js asset"),
        ("js/akibiyori-reading.js", "/js/akibiyori-reading.js asset"),
        ("icons/search.svg", "/icons/search.svg asset"),
        ("pagefind", "/pagefind/ Pagefind bundle"),
        (NOTICE_DIRECTORY, "built-in licence notice bundle"),
    ];
    if has_brand_icon {
        assets.push(("icons/brand.png", "/icons/brand.png asset"));
    }
    assets.extend(
        theme_paths
            .iter()
            .map(|path| (path.as_str(), "theme asset")),
    );
    for (asset_path, route_label) in assets {
        let folded_asset = asset_path.to_ascii_lowercase();
        if targets
            .insert(folded_asset, route_label.to_owned())
            .is_some()
        {
            return Err(Error::Invalid(format!(
                "public route collides with generated asset {route_label}"
            )));
        }
    }
    if icon_pack.is_some() {
        for path in icons::public_paths() {
            if targets
                .insert(
                    path.to_ascii_lowercase(),
                    format!("/{path} icon pack asset"),
                )
                .is_some()
            {
                return Err(Error::Invalid(format!(
                    "public route collides with icon pack asset {path}"
                )));
            }
        }
    }
    let entries: Vec<(String, String)> = targets.into_iter().collect();
    for (file, route) in &entries {
        if let Some((nested, nested_route)) = entries.iter().find(|(candidate, _)| {
            candidate.starts_with(file) && candidate.as_bytes().get(file.len()) == Some(&b'/')
        }) {
            return Err(Error::Invalid(format!(
                "public file/directory collision between {route:?} ({file}) and {nested_route:?} ({nested})"
            )));
        }
    }
    Ok(())
}

fn yaml_quote(value: &str) -> String {
    let mut escaped = String::new();
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            character if character.is_control() => {
                escaped.push_str(&format!("\\u{:04X}", character as u32));
            }
            character => escaped.push(character),
        }
    }
    format!("\"{escaped}\"")
}

fn serialize_json(value: &impl Serialize) -> Result<Vec<u8>, Error> {
    serde_json::to_vec_pretty(value)
        .map_err(|error| Error::Invalid(format!("failed to serialize generated JSON: {error}")))
}

fn write_all(output: &Path, files: &[PendingFile]) -> Result<(), Error> {
    if !output.exists() {
        std::fs::create_dir_all(output).map_err(|error| Error::write(output, error))?;
    }
    for file in files {
        let destination = output.join(&file.path);
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).map_err(|error| Error::write(parent, error))?;
        }
        std::fs::write(&destination, &file.contents)
            .map_err(|error| Error::write(&destination, error))?;
    }
    Ok(())
}

fn validate_file_tree(files: &[PendingFile]) -> Result<(), Error> {
    let mut paths = BTreeSet::new();
    for file in files {
        if !paths.insert(file.path.clone()) {
            return Err(Error::Invalid(format!(
                "multiple generated inputs target {}",
                file.path.display()
            )));
        }
    }
    for path in &paths {
        if let Some(parent) = paths
            .iter()
            .find(|other| *other != path && path.starts_with(other))
        {
            return Err(Error::Invalid(format!(
                "generated file {} conflicts with nested output {}",
                parent.display(),
                path.display()
            )));
        }
    }
    Ok(())
}
