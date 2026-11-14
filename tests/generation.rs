use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use akibiyori::{BuildOptions, Error, ShowcaseOptions, build, generate, generate_with_showcase};
use serde_json::{Value, json};
use tempfile::TempDir;

fn example_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/observatory")
}

#[cfg(not(feature = "bundled-build"))]
#[test]
fn no_default_features_resolves_empty_cli_engine_selections_through_path() {
    let temp = TempDir::new().expect("external-tool build root");
    let output = temp.path().join("build");
    let result = Command::new(env!("CARGO_BIN_EXE_akibiyori"))
        .current_dir(temp.path())
        .args(["build", "--config"])
        .arg(example_root().join("config.json"))
        .args(["--output"])
        .arg(&output)
        .output()
        .expect("run CLI with default external command selections");

    assert!(
        result.status.success(),
        "no-default external build failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(output.join("site/index.html").is_file());
    assert!(output.join("site/pagefind/pagefind-entry.json").is_file());
}

fn generate_example(config: &str, output: &Path) -> akibiyori::GenerationReport {
    generate(&example_root().join(config), output, "")
        .expect("Observatory example generation succeeds")
}

fn assert_token_stylesheet_link(html: &str, href: &str) {
    let link = format!("<link rel=\"stylesheet\" href=\"{href}\">");
    assert_eq!(
        html.matches(&link).count(),
        1,
        "one token stylesheet link: {href}"
    );
    let fonts = html
        .find("/css/akibiyori-fonts.css")
        .expect("font stylesheet link");
    let vendor = html
        .find("/css/fumadocs-reference.css")
        .expect("vendor stylesheet link");
    let tokens = html.find(href).expect("token stylesheet link");
    let adapter = html
        .find("/css/akibiyori.css")
        .expect("adapter stylesheet link");
    assert!(
        fonts < vendor && vendor < tokens && tokens < adapter,
        "stylesheet order is fonts, vendor, tokens, adapter"
    );
}

fn file_map(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(root: &Path, current: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(current).expect("read temp tree") {
            let entry = entry.expect("read temp entry");
            let path = entry.path();
            if entry.file_type().expect("file type").is_dir() {
                walk(root, &path, files);
            } else {
                files.insert(
                    path.strip_prefix(root)
                        .expect("relative path")
                        .to_path_buf(),
                    fs::read(path).expect("read file"),
                );
            }
        }
    }
    let mut files = BTreeMap::new();
    walk(root, root, &mut files);
    files
}

fn assert_model_field_links_resolve(site_root: &Path, base_path: &str) -> usize {
    let files = file_map(site_root);
    let model_prefix = format!("{base_path}/reference/models/");
    let mut links = 0;

    for (source_path, bytes) in &files {
        if source_path
            .extension()
            .and_then(|extension| extension.to_str())
            != Some("html")
        {
            continue;
        }
        let source = String::from_utf8_lossy(bytes);
        let mut remaining = source.as_ref();
        while let Some(start) = remaining.find("href=\"") {
            let value = &remaining[start + "href=\"".len()..];
            let Some(end) = value.find('"') else {
                break;
            };
            let href = &value[..end];
            remaining = &value[end + 1..];
            let Some((path, fragment)) = href.split_once('#') else {
                continue;
            };
            if !path.starts_with(&model_prefix) || !fragment.starts_with("field-") {
                continue;
            }
            let route = path
                .strip_prefix(base_path)
                .expect("model target retains the requested base path")
                .trim_start_matches('/');
            let target_path = Path::new(route).join("index.html");
            let target = files.get(&target_path).unwrap_or_else(|| {
                panic!("model field link from {source_path:?} has no destination {target_path:?}")
            });
            let target = String::from_utf8_lossy(target);
            assert!(
                target.contains(&format!("id=\"{fragment}\"")),
                "model field link from {source_path:?} points to absent {fragment:?} at {target_path:?}"
            );
            links += 1;
        }
    }

    assert!(links > 0, "native output contains model field links");
    links
}

fn heading_id(html: &str, heading: &str) -> String {
    let end = html
        .find(&format!(">{heading}</h3>"))
        .unwrap_or_else(|| panic!("rendered h3 heading {heading:?} exists"));
    let id_start = html[..end]
        .rfind("id=\"")
        .map(|start| start + "id=\"".len())
        .unwrap_or_else(|| panic!("rendered h3 heading {heading:?} has an id"));
    let id_end = html[id_start..end]
        .find('"')
        .map(|offset| id_start + offset)
        .unwrap_or_else(|| panic!("rendered h3 heading {heading:?} has a closed id attribute"));
    html[id_start..id_end].to_owned()
}

fn retained_control(id: &str) -> Value {
    let inputs: Value = serde_json::from_str(include_str!("fixtures/structural-controls.json"))
        .expect("generic structural controls JSON");
    inputs["cases"]
        .as_array()
        .expect("structural control cases")
        .iter()
        .find(|case| case["id"] == id)
        .unwrap_or_else(|| panic!("structural control {id:?} exists"))["spec"]
        .clone()
}

fn generated_source_path(root: &Path, route: &str) -> Option<PathBuf> {
    let manifest: Value = serde_json::from_slice(
        &fs::read(root.join("_data/akibiyori-manifest.json")).expect("generated manifest"),
    )
    .expect("manifest JSON");
    manifest["content_source_files"][route]
        .as_str()
        .map(|path| root.join(path))
}

fn generated_source(root: &Path, route: &str) -> String {
    fs::read_to_string(generated_source_path(root, route).expect("generated route source mapping"))
        .expect("generated source page")
}

fn response_panel<'a>(html: &'a str, status: &str) -> &'a str {
    let marker = format!("data-choice-label=\"{status}\"");
    let marker_at = html
        .find(&marker)
        .unwrap_or_else(|| panic!("missing response status {status:?}"));
    let start = html[..marker_at]
        .rfind("<section class=\"operation-response\"")
        .expect("response status is inside an operation response panel");
    let end = html[marker_at..]
        .find("<section class=\"operation-response\"")
        .map(|offset| marker_at + offset)
        .unwrap_or(html.len());
    &html[start..end]
}

fn parameter_card<'a>(html: &'a str, name: &str) -> &'a str {
    let marker = format!("data-parameter-name=\"{name}\"");
    let marker_at = html
        .find(&marker)
        .unwrap_or_else(|| panic!("missing parameter {name:?}"));
    let start = html[..marker_at]
        .rfind("<section class=\"parameter-card\"")
        .expect("parameter identity is inside a card");
    let end = html[marker_at..]
        .find("<section class=\"parameter-card\"")
        .map(|offset| marker_at + offset)
        .unwrap_or(html.len());
    &html[start..end]
}

fn parameter_primary_value(card: &str) -> &str {
    card.split("<details class=\"parameter-source\"")
        .next()
        .expect("Parameter source group follows the primary value")
}

fn source_code_for_caption<'a>(fragment: &'a str, caption: &str) -> &'a str {
    let marker = format!("<figcaption>{caption} ");
    let caption_at = fragment
        .find(&marker)
        .unwrap_or_else(|| panic!("missing source figure {caption:?}"));
    let code_start = caption_at
        + fragment[caption_at..]
            .find("<pre tabindex=\"0\"><code>")
            .expect("figure code follows its caption")
        + "<pre tabindex=\"0\"><code>".len();
    let code_end = code_start
        + fragment[code_start..]
            .find("</code></pre>")
            .expect("figure code closes");
    &fragment[code_start..code_end]
}

fn concise_schema_view(markdown: &str) -> &str {
    markdown
        .split_once("<section><h2 id=\"source-")
        .map(|(concise, _)| concise)
        .expect("original source JSON section boundary")
}

fn run_cli(config: &Path, output: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_akibiyori"))
        .args([
            "generate",
            "--config",
            config.to_str().expect("config path UTF-8"),
            "--output",
            output.to_str().expect("output path UTF-8"),
        ])
        .output()
        .expect("run actual Akibiyori CLI")
}

fn native_program(name: &str, fallback: &str) -> PathBuf {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from(fallback), PathBuf::from)
}

fn assert_site_routes_exist(site: &Path, manifest: &Value) {
    let routes = manifest["content_source_files"]
        .as_object()
        .expect("content route map");
    assert_eq!(
        routes.len(),
        17,
        "three authored + two operations + nine models + indexes + search"
    );
    for route in routes.keys() {
        let relative = if route == "/" {
            PathBuf::from("index.html")
        } else {
            PathBuf::from(route.trim_start_matches('/')).join("index.html")
        };
        assert!(
            site.join(relative).is_file(),
            "missing rendered route {route}"
        );
    }
}

#[test]
fn real_native_builds_cover_root_and_project_prefix() {
    let temp = TempDir::new().expect("build temp root");
    let config = example_root().join("config.json");
    let mut root_options = BuildOptions::new(&config, temp.path().join("root-build"));
    root_options.cobalt = native_program("COBALT", "cobalt");
    root_options.pagefind = native_program("PAGEFIND", "pagefind");
    let root_report = build(&root_options).expect("real root Cobalt and Pagefind build");
    assert_eq!(root_report.generation.authored_pages, 3);
    assert_eq!(root_report.generation.operation_pages, 2);
    assert_eq!(root_report.generation.model_pages, 9);
    assert_eq!(root_report.site_root, temp.path().join("root-build/site"));
    assert_eq!(root_report.served_dir, root_report.site_root);

    let root_manifest: Value = serde_json::from_slice(
        &fs::read(root_report.source_dir.join("_data/akibiyori-manifest.json"))
            .expect("root manifest"),
    )
    .expect("root manifest JSON");
    assert_site_routes_exist(&root_report.served_dir, &root_manifest);
    let root_home = fs::read_to_string(root_report.served_dir.join("index.html"))
        .expect("built authored home page");
    let token_css = include_bytes!("../theme/css/akibiyori-tokens.css");
    assert_eq!(
        fs::read(root_report.source_dir.join("css/akibiyori-tokens.css"))
            .expect("generated root token CSS"),
        token_css
    );
    assert_eq!(
        fs::read(root_report.served_dir.join("css/akibiyori-tokens.css"))
            .expect("served root token CSS"),
        token_css
    );
    assert!(root_home.contains("<h1>Observatory Catalog</h1>"));
    assert!(!root_home.contains("# Observatory Catalog"));
    assert!(!root_home.contains("class=\"brand-icon\""));
    assert!(!root_report.served_dir.join("icons/brand.png").exists());
    assert!(root_home.contains("<section class=\"sidebar-group\"><h2>Documentation</h2>"));
    assert!(!root_home.contains(r#"data-sidebar-page-link"><span>Operations</span>"#));
    let root_reference = fs::read_to_string(root_report.served_dir.join("reference/index.html"))
        .expect("built root reference page");
    assert!(root_reference.contains("<h2 class=\"reference-section-heading\">API Reference</h2>"));
    assert!(root_reference.contains("href=\"/reference/models/\">Models</a>"));
    assert!(root_home.contains("sidebar-icon-initial"));
    assert!(root_home.contains("class=\"sidebar-link-icon\""));
    assert!(
        root_home
            .contains("<nav class=\"breadcrumbs\" aria-label=\"Breadcrumb\" data-pagefind-ignore>")
    );
    let root_search = fs::read_to_string(root_report.served_dir.join("search/index.html"))
        .expect("built root search page");
    assert_token_stylesheet_link(&root_home, "/css/akibiyori-tokens.css");
    assert_token_stylesheet_link(&root_search, "/css/akibiyori-tokens.css");
    assert!(!root_search.contains("class=\"brand-icon\""));
    assert!(root_search.contains("/pagefind/pagefind-ui.js"));
    assert!(root_search.contains("/pagefind/pagefind-ui.css"));
    assert!(root_search.contains("data-pagefind-ignore"));
    let root_guide = fs::read_to_string(
        root_report
            .served_dir
            .join("docs/reading-an-observation/index.html"),
    )
    .expect("built root guide");
    assert!(root_guide.contains("data-pagefind-body"));
    assert!(
        root_report
            .served_dir
            .join("pagefind/pagefind-ui.js")
            .is_file()
    );
    assert!(
        root_report
            .served_dir
            .join("pagefind/pagefind-ui.css")
            .is_file()
    );
    let pagefind_entry: Value = serde_json::from_slice(
        &fs::read(root_report.served_dir.join("pagefind/pagefind-entry.json"))
            .expect("Pagefind entry metadata"),
    )
    .expect("Pagefind entry JSON");
    assert_eq!(pagefind_entry["version"], "1.5.2");
    assert_eq!(pagefind_entry["languages"]["en"]["page_count"], 16);
    assert!(
        fs::read_to_string(root_report.served_dir.join("pagefind/pagefind-ui.js"))
            .expect("bundled Pagefind UI")
            .contains("PagefindUI")
    );
    assert!(
        fs::read_dir(root_report.served_dir.join("pagefind"))
            .expect("Pagefind output")
            .any(|entry| entry
                .expect("Pagefind entry")
                .file_name()
                .to_string_lossy()
                .starts_with("wasm."))
    );

    let mut prefix_options = BuildOptions::new(&config, temp.path().join("prefix-build"));
    prefix_options.base_path = "/akibiyori-test".to_owned();
    prefix_options.cobalt = native_program("COBALT", "cobalt");
    prefix_options.pagefind = native_program("PAGEFIND", "pagefind");
    let prefix_report = build(&prefix_options).expect("real prefixed Cobalt and Pagefind build");
    assert_eq!(
        prefix_report.served_dir,
        temp.path().join("prefix-build/site/akibiyori-test")
    );
    let prefix_manifest: Value = serde_json::from_slice(
        &fs::read(
            prefix_report
                .source_dir
                .join("_data/akibiyori-manifest.json"),
        )
        .expect("prefix manifest"),
    )
    .expect("prefix manifest JSON");
    assert_site_routes_exist(&prefix_report.served_dir, &prefix_manifest);
    let prefix_entry: Value = serde_json::from_slice(
        &fs::read(
            prefix_report
                .served_dir
                .join("pagefind/pagefind-entry.json"),
        )
        .expect("prefixed Pagefind metadata"),
    )
    .expect("prefixed Pagefind JSON");
    assert_eq!(prefix_entry["languages"]["en"]["page_count"], 16);
    let prefix_search = fs::read_to_string(prefix_report.served_dir.join("search/index.html"))
        .expect("built prefixed search page");
    assert_eq!(
        fs::read(prefix_report.source_dir.join("css/akibiyori-tokens.css"))
            .expect("generated prefix token CSS"),
        token_css
    );
    assert_eq!(
        fs::read(prefix_report.served_dir.join("css/akibiyori-tokens.css"))
            .expect("served prefix token CSS"),
        token_css
    );
    assert_token_stylesheet_link(&prefix_search, "/akibiyori-test/css/akibiyori-tokens.css");
    assert!(!prefix_search.contains("class=\"brand-icon\""));
    assert!(prefix_search.contains("/akibiyori-test/pagefind/pagefind-ui.js"));
    assert!(prefix_search.contains("data-base-path=\"/akibiyori-test\""));
    assert!(!prefix_search.contains("/akibiyori-test/akibiyori-test/"));
    let prefix_home = fs::read_to_string(prefix_report.served_dir.join("index.html"))
        .expect("built prefixed authored home page");
    assert_token_stylesheet_link(&prefix_home, "/akibiyori-test/css/akibiyori-tokens.css");
    assert!(!prefix_home.contains("class=\"brand-icon\""));
    assert!(!prefix_report.served_dir.join("icons/brand.png").exists());
    assert!(prefix_home.contains("<section class=\"sidebar-group\"><h2>Documentation</h2>"));
    assert!(!prefix_home.contains(r#"data-sidebar-page-link"><span>Operations</span>"#));
    let prefix_reference =
        fs::read_to_string(prefix_report.served_dir.join("reference/index.html"))
            .expect("built prefixed reference page");
    assert!(
        prefix_reference.contains("<h2 class=\"reference-section-heading\">API Reference</h2>")
    );
    assert!(prefix_reference.contains("href=\"/akibiyori-test/reference/models/\">Models</a>"));
    assert!(prefix_home.contains("sidebar-icon-initial"));
    assert!(prefix_home.contains("class=\"sidebar-link-icon\""));
    let prefix_guide = fs::read_to_string(
        prefix_report
            .served_dir
            .join("docs/reading-an-observation/index.html"),
    )
    .expect("built prefixed guide");
    assert!(prefix_guide.contains("href=\"/akibiyori-test/reference/\""));
    assert!(prefix_guide.contains("/akibiyori-test/css/akibiyori.css"));
    assert!(!prefix_guide.contains("/akibiyori-test/akibiyori-test/"));
}

#[test]
fn configured_section_wayfinding_uses_authored_routes_at_root_and_prefix() {
    let temp = TempDir::new().expect("configured wayfinding fixture");
    let input = temp.path().join("input");
    fs::create_dir_all(&input).expect("create configured fixture");
    let spec = json!({
        "openapi":"3.0.0",
        "info":{"title":"Synthetic guide","version":"1"},
        "paths":{"/things":{"get":{"operationId":"listThings","tags":["Things"],"responses":{"200":{"description":"ok","content":{"application/json":{"schema":{"$ref":"#/components/schemas/Thing"}}}}}}}},
        "components":{"schemas":{"Thing":{"type":"object","properties":{"id":{"type":"string"}}}}}
    });
    fs::write(input.join("spec.json"), serde_json::to_vec(&spec).unwrap()).unwrap();
    fs::write(input.join("intro.md"), "A legacy root entry.\n").unwrap();
    fs::write(input.join("manual.md"), "Handbook landing.\n").unwrap();
    fs::write(input.join("reference.md"), "API overview.\n").unwrap();
    let config = json!({
        "version":1,
        "title":"Shared wayfinding fixture",
        "contracts":[{"id":"synthetic","label":"Synthetic","path":"spec.json"}],
        "pages":[
            {"source":"intro.md","title":"Introduction","route":"/"},
            {"source":"manual.md","title":"Manual landing","route":"/manual/","document":{"description":"Configured documentation home."}},
            {"source":"reference.md","title":"Reference overview","route":"/reference/"}
        ],
        "sidebar_sections":[
            {"label":"Endpoints","href":"/reference/"},
            {"label":"Handbook","href":"/manual/"}
        ],
        "reference":{"layout":"columns"},
        "reference_sidebar":{"overview_label":"Overview"}
    });
    let config_path = input.join("config.json");
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();

    for (prefix, name) in [("", "root"), ("/wayfinding-prefix", "prefix")] {
        let output = temp.path().join(name);
        let mut options = BuildOptions::new(&config_path, &output);
        options.base_path = prefix.to_owned();
        options.cobalt = native_program("COBALT", "cobalt");
        options.pagefind = native_program("PAGEFIND", "pagefind");
        let report = build(&options).expect("actual Cobalt and Pagefind build");
        let route = |path: &str| report.served_dir.join(path.trim_start_matches('/'));
        let manual_home = format!("{prefix}/manual/");
        let reference = format!("{prefix}/reference/");
        let index = fs::read_to_string(route("/index.html")).expect("read authored root");
        assert!(index.contains("<span data-section-label>Handbook</span>"));
        assert!(index.contains("data-section-current-label>Handbook</span>"));
        assert!(!index.contains("class=\"sidebar-group showcase-group\""));
        assert!(index.contains(&format!(
            "data-sidebar-section href=\"{manual_home}\" aria-current=\"true\""
        )));
        assert!(index.contains(&format!("<li><a href=\"{manual_home}\">Handbook</a></li>")));
        let site: Value = serde_json::from_slice(
            &fs::read(report.source_dir.join("_data/akibiyori_site.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(site["home_href"], manual_home);
        assert_eq!(site["home_label"], "Handbook");
        let manual = fs::read_to_string(route("/manual/index.html"))
            .expect("read configured document-header home");
        assert!(manual.contains("<li>Handbook</li><li aria-current=\"page\">Manual landing</li>"));
        assert!(manual.contains("<header class=\"document-header\">"));
        for path in [
            "/",
            "/manual/",
            "/reference/",
            "/reference/listThings/",
            "/reference/models/synthetic/Thing/",
            "/reference/operations/",
            "/reference/models/",
            "/search/",
        ] {
            let source = generated_source(&report.source_dir, path);
            assert!(
                source.contains("reader_section:"),
                "{path} emits reader section data"
            );
            assert!(
                source.contains("sidebar_section_href:"),
                "{path} emits section href data"
            );
            assert!(
                source.contains("sidebar_section_label:"),
                "{path} emits section label data"
            );
            assert!(
                source.contains("reader_section: \"documentation\"")
                    || source.contains("reader_section: \"reference\"")
            );
        }

        let overview =
            fs::read_to_string(route("/reference/index.html")).expect("read reference overview");
        assert!(
            overview
                .contains("<li>Endpoints</li><li aria-current=\"page\">Reference overview</li>")
        );
        assert!(overview.contains("aria-current=\"true\""));
        let operation = fs::read_to_string(route("/reference/listThings/index.html"))
            .expect("read generated operation");
        assert!(operation.contains(&format!("<li><a href=\"{reference}\">Endpoints</a></li>")));
        assert!(
            operation.contains("GET /things"),
            "operation title remains visible"
        );
        let model = fs::read_to_string(route("/reference/models/synthetic/Thing/index.html"))
            .expect("read generated model");
        assert!(model.contains(&format!("<li><a href=\"{reference}\">Endpoints</a></li>")));
        assert!(model.contains(&format!(
            "<li><a href=\"{prefix}/reference/models/\">Models</a></li>"
        )));
        for (path, heading) in [
            ("/reference/operations/index.html", "Operations"),
            ("/reference/models/index.html", "Models"),
        ] {
            let page = fs::read_to_string(route(path)).expect("read generated index");
            assert_eq!(page.matches("<h1>").count(), 1, "{path} has one H1");
            assert!(page.contains(&format!("<h1>{heading}</h1>")));
        }
    }
}

#[test]
fn real_native_reference_specimen_renders_shell_components_and_syntax_tokens() {
    let temp = TempDir::new().expect("reference specimen build root");
    let config = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/fumadocs-reference.json");
    let mut options = BuildOptions::new(&config, temp.path().join("reference-build"));
    options.cobalt = native_program("COBALT", "cobalt");
    options.pagefind = native_program("PAGEFIND", "pagefind");
    let report = build(&options).expect("real Cobalt and Pagefind reference build");
    assert_eq!(report.generation.authored_pages, 3);
    assert_eq!(report.generation.operation_pages, 2);
    assert_eq!(report.generation.model_pages, 9);

    let home = fs::read_to_string(report.served_dir.join("index.html"))
        .expect("rendered Quick Start page");
    let brand_icon = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples/fumadocs-reference/assets/leaves-x64.png");
    let brand_icon_bytes = fs::read(&brand_icon).expect("selected brand icon fixture");
    assert_eq!(brand_icon_bytes.len(), 7_631);
    assert!(home.contains(
        "src=\"/icons/brand.png\" width=\"20\" height=\"20\" alt=\"\" aria-hidden=\"true\""
    ));
    assert_eq!(
        fs::read(report.served_dir.join("icons/brand.png")).expect("emitted brand icon"),
        brand_icon_bytes
    );
    let site_data: Value = serde_json::from_slice(
        &fs::read(report.source_dir.join("_data/akibiyori_site.json")).expect("brand site data"),
    )
    .expect("brand site data JSON");
    assert_eq!(site_data["icon_href"], "/icons/brand.png");
    let html_start = home.find("<html ").expect("rendered html opening tag");
    let html_end = home[html_start..]
        .find('>')
        .map(|end| html_start + end)
        .expect("closed html opening tag");
    let html_opening = &home[html_start..html_end];
    for expected in [
        "lang=\"en\"",
        "class=\"dark\"",
        "data-aki-theme=\"fumadocs\"",
        "data-aki-mode=\"dark\"",
    ] {
        assert!(
            html_opening.contains(expected),
            "opening html tag lacks {expected}"
        );
    }
    for expected in [
        "<body class=\"framework relative flex min-h-screen flex-col\">",
        "id=\"fd-spacious-layout\"",
        "id=\"nd-sidebar\"",
        "id=\"nd-page-panel\"",
        "id=\"nd-page\"",
        "id=\"nd-toc\"",
        "class=\"sidebar-section-summary",
        "data-sidebar-section href=\"/\"",
        "data-sidebar-section href=\"/reference/\"",
        "class=\"lucide lucide-rocket\"",
        "class=\"lucide lucide-circle-help\"",
        "class=\"sidebar-collapse",
        "id=\"sidebar-reopen\"",
        "aria-label=\"Search documentation\"",
        "class=\"prose flex-1 text-fd-foreground/90\"",
        "class=\"flex gap-2 my-4 rounded-xl border bg-fd-card p-3 ps-1 text-sm text-fd-card-foreground\"",
        "class=\"not-prose mb-2 w-fit shadow-md rounded-lg border bg-fd-muted p-1.5 text-fd-muted-foreground [&amp;_svg]:size-4\"",
        "<details>",
        "/css/fumadocs-reference.css",
        "/css/akibiyori-fonts.css",
        "/js/akibiyori-reading.js",
    ] {
        assert!(
            home.contains(expected),
            "missing native reference fragment: {expected}"
        );
    }
    assert!(!home.contains("<link rel=\"preload\" href=\"/fonts/"));
    let generated_font_css = fs::read_to_string(report.served_dir.join("css/akibiyori-fonts.css"))
        .expect("generated demand-loaded font stylesheet");
    assert!(generated_font_css.contains("url(\"../fonts/geist-latin.woff2\")"));
    let selected_font =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("theme/vendor/fonts/geist-latin.woff2");
    assert_eq!(
        fs::read(report.served_dir.join("fonts/geist-latin.woff2")).unwrap(),
        fs::read(selected_font).unwrap()
    );
    assert_eq!(home.matches("id=\"aki-author-theme\"").count(), 0);
    assert_eq!(home.matches("name=\"aki-profile\"").count(), 2);
    assert_eq!(home.matches("/js/akibiyori-mode.js").count(), 1);
    assert_eq!(home.matches("<h1 class=\"document-title").count(), 1);
    assert!(home.contains("Getting Started with Fumadocs"));
    assert!(home.contains("Using an AI agent?"));
    assert!(home.contains("Copy the setup instructions into your agent (Claude Code, Cursor, Codex, etc.), it will follow the recommended way to set up a docs site."));
    assert!(home.contains("apps/docs/components/agent-instructions.md"));
    assert!(home.contains("The source of your content, can be a CMS or local data layers like"));
    assert!(home.contains(
        "<a href=\"/reference/operations/\" data-sidebar-page-link><span>Operations</span></a>"
    ));
    assert!(
        home.contains(
            "<a href=\"/reference/models/\" data-sidebar-page-link><span>Models</span></a>"
        )
    );
    assert!(home.contains("<span class=\"sidebar-icon-initial\">C</span></span><span data-section-label>Catalog API</span>"));
    assert!(home.contains(
        "Read our in-depth <a href=\"docs/what-is-fumadocs/\">What is Fumadocs</a> introduction."
    ));
    let callout_start = home
        .find("<p class=\"font-medium my-0!\">Want to learn more?</p>")
        .expect("authored Quick Start callout");
    let callout_end = home[callout_start..]
        .find("</aside>")
        .map(|offset| callout_start + offset + "</aside>".len())
        .expect("Quick Start callout close");
    let callout = &home[callout_start..callout_end];
    assert!(callout.contains("href=\"docs/what-is-fumadocs/\""));
    assert!(!callout.contains("href=\"/docs/what-is-fumadocs/\""));
    assert!(home.contains("A minimum version of Node.js 22 required."));
    assert!(!home.contains("### For Astro"));
    assert!(home.contains("<svg aria-hidden=\"true\""));
    assert!(report.served_dir.join("icons/search.svg").is_file());

    let reference = fs::read_to_string(report.served_dir.join("reference/index.html"))
        .expect("rendered generated reference overview");
    assert!(reference.contains("Catalog API reference"));
    assert!(reference.contains("Observatory Catalog contract"));
    let cards_start = reference
        .find("<div class=\"cards-grid\">")
        .expect("reference destination cards");
    let cards_end = reference[cards_start..]
        .find("</div>")
        .map(|offset| cards_start + offset)
        .expect("reference cards close");
    let cards = &reference[cards_start..cards_end];
    assert!(cards.contains("href=\"operations/\""));
    assert!(cards.contains("href=\"models/\""));
    assert!(!cards.contains("href=\"/reference/operations/\""));
    assert!(!cards.contains("href=\"/reference/models/\""));
    for target in [
        "docs/what-is-fumadocs/index.html",
        "reference/operations/index.html",
        "reference/models/index.html",
    ] {
        assert!(report.served_dir.join(target).is_file(), "missing {target}");
    }
    assert!(reference.contains("class=\"fd-steps\""));
    assert!(reference.contains("class=\"language-json highlighter-syntect\""));
    assert!(reference.contains("c-string c-quoted c-double c-json"));
    assert!(home.contains("class=\"language-bash highlighter-syntect\""));
    assert!(home.contains("c-variable c-function c-shell"));

    let search = fs::read_to_string(report.served_dir.join("search/index.html"))
        .expect("rendered search page");
    assert!(search.contains("class=\"reference-scroll-row search-scroll-row\""));
    assert!(search.contains("id=\"sidebar-reopen\""));
    assert!(search.contains(
        "src=\"/icons/brand.png\" width=\"20\" height=\"20\" alt=\"\" aria-hidden=\"true\""
    ));
    let shell_css =
        fs::read_to_string(report.served_dir.join("css/akibiyori.css")).expect("shell CSS");
    for expected in [
        "--pagefind-ui-text:",
        "--pagefind-ui-background:",
        "--pagefind-ui-border:",
        "--pagefind-ui-primary:",
        "--pagefind-ui-tag:",
        "--pagefind-ui-font:",
        ".search-scroll-row { min-height: 0; overflow: auto; }",
    ] {
        assert!(
            shell_css.contains(expected),
            "missing search style: {expected}"
        );
    }

    let what = fs::read_to_string(report.served_dir.join("docs/what-is-fumadocs/index.html"))
        .expect("rendered source-derived What page");
    assert_eq!(what.matches("<h1 ").count(), 1);
    assert!(what.contains("Introducing Fumadocs, a docs framework that you can break."));
    assert!(what.contains("href=\"https://github.com/fuma-nama/fumadocs/blob/0cd7bd4a0b7a1fa911e61bbce1242695b1c9e9ef/apps/docs/content/docs/(framework)/what-is-fumadocs.mdx\""));
    assert!(what.contains("<textarea hidden data-markdown-source data-pagefind-ignore>"));
    assert!(what.contains("&#35;&#32;&#87;&#104;&#97;&#116;&#32;&#105;&#115;&#32;&#70;&#117;&#109;&#97;&#100;&#111;&#99;&#115;"));
    let header_end = what.find("</header>").expect("source header boundary");
    let prose_start = what
        .find("<div class=\"prose flex-1 text-fd-foreground/90\">")
        .expect("prose body boundary");
    assert!(header_end < prose_start);
    assert!(what[prose_start..].contains("The <strong>Fumadocs</strong> framework refers to a combination of UI + Core + Content Source"));
    assert!(reference.contains("<h4>External source page</h4>"));
    assert!(reference.contains("https://fumadocs.dev/reference/"));
    assert!(report.served_dir.join("pagefind/pagefind-ui.js").is_file());
    let pagefind: Value = serde_json::from_slice(
        &fs::read(report.served_dir.join("pagefind/pagefind-entry.json"))
            .expect("real Pagefind entry"),
    )
    .expect("Pagefind entry JSON");
    assert_eq!(pagefind["version"], "1.5.2");
    assert_eq!(pagefind["languages"]["en"]["page_count"], 16);

    let mut prefix_options = BuildOptions::new(&config, temp.path().join("reference-prefix-build"));
    prefix_options.base_path = "/fumadocs-reference".to_owned();
    prefix_options.cobalt = native_program("COBALT", "cobalt");
    prefix_options.pagefind = native_program("PAGEFIND", "pagefind");
    let prefix_report = build(&prefix_options).expect("real prefixed Cobalt and Pagefind build");
    let prefix_home = fs::read_to_string(prefix_report.served_dir.join("index.html"))
        .expect("prefixed Quick Start page");
    assert!(prefix_home.contains(
        "src=\"/fumadocs-reference/icons/brand.png\" width=\"20\" height=\"20\" alt=\"\" aria-hidden=\"true\""
    ));
    assert_eq!(
        fs::read(prefix_report.served_dir.join("icons/brand.png"))
            .expect("prefixed emitted brand icon"),
        brand_icon_bytes
    );
    let prefix_site_data: Value = serde_json::from_slice(
        &fs::read(prefix_report.source_dir.join("_data/akibiyori_site.json"))
            .expect("prefixed brand site data"),
    )
    .expect("prefixed brand site data JSON");
    assert_eq!(
        prefix_site_data["icon_href"],
        "/fumadocs-reference/icons/brand.png"
    );
    let prefix_callout_start = prefix_home
        .find("<p class=\"font-medium my-0!\">Want to learn more?</p>")
        .expect("prefixed authored callout");
    let prefix_callout_end = prefix_home[prefix_callout_start..]
        .find("</aside>")
        .map(|offset| prefix_callout_start + offset + "</aside>".len())
        .expect("prefixed callout close");
    let prefix_callout = &prefix_home[prefix_callout_start..prefix_callout_end];
    assert!(prefix_callout.contains("href=\"docs/what-is-fumadocs/\""));
    assert!(!prefix_callout.contains("href=\"/docs/what-is-fumadocs/\""));
    let prefix_reference =
        fs::read_to_string(prefix_report.served_dir.join("reference/index.html"))
            .expect("prefixed reference overview");
    let prefix_cards_start = prefix_reference
        .find("<div class=\"cards-grid\">")
        .expect("prefixed reference destination cards");
    let prefix_cards_end = prefix_reference[prefix_cards_start..]
        .find("</div>")
        .map(|offset| prefix_cards_start + offset)
        .expect("prefixed reference cards close");
    let prefix_cards = &prefix_reference[prefix_cards_start..prefix_cards_end];
    assert!(prefix_cards.contains("href=\"operations/\""));
    assert!(prefix_cards.contains("href=\"models/\""));
    assert!(!prefix_cards.contains("href=\"/reference/operations/\""));
    assert!(!prefix_cards.contains("href=\"/reference/models/\""));
    for target in [
        "docs/what-is-fumadocs/index.html",
        "reference/operations/index.html",
        "reference/models/index.html",
    ] {
        assert!(
            prefix_report.served_dir.join(target).is_file(),
            "missing {target}"
        );
    }
}

#[test]
fn corrected_planets_fixture_changes_only_the_four_accepted_reference_values() {
    let original = include_bytes!("../examples/fumadocs-reference/scalar.yaml");
    let corrected = include_bytes!("../examples/fumadocs-reference/planets-corrected.yaml");
    assert_eq!(original.len(), 46_552);
    assert_eq!(corrected.len(), 46_656);
    let mut expected = original
        .split_inclusive(|byte| *byte == b'\n')
        .map(<[u8]>::to_vec)
        .collect::<Vec<_>>();
    let changes = [
        (134, b"                    $ref: '#/components/schemas/Planet'".as_slice(), b"                    $ref: 'https://example.invalid/planets.openapi#/components/schemas/Planet'".as_slice()),
        (135, b"                $ref: '#/components/schemas/PaginatedResource'".as_slice(), b"                $ref: 'https://galaxy.scalar.com/schemas/PaginatedResource'".as_slice()),
        (144, b"                    $ref: '#/components/schemas/Planet'".as_slice(), b"                    $ref: 'https://example.invalid/planets.openapi#/components/schemas/Planet'".as_slice()),
        (145, b"                $ref: '#/components/schemas/PaginatedResource'".as_slice(), b"                $ref: 'https://galaxy.scalar.com/schemas/PaginatedResource'".as_slice()),
    ];
    for (line_number, old, new) in changes {
        let line = &mut expected[line_number - 1];
        let newline = line.ends_with(b"\n");
        if newline {
            line.pop();
        }
        assert_eq!(
            line.as_slice(),
            old,
            "unexpected original line {line_number}"
        );
        line.clear();
        line.extend_from_slice(new);
        if newline {
            line.push(b'\n');
        }
    }
    assert_eq!(expected.concat().as_slice(), corrected);
}

#[test]
fn original_planets_contract_fails_at_its_unregistered_resource_reference() {
    let temp = TempDir::new().expect("temporary source root");
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/fumadocs-reference/scalar.yaml"),
        temp.path().join("scalar.yaml"),
    )
    .expect("copy exact source fixture into isolated test input");
    fs::write(temp.path().join("reference.md"), "# Reference\n")
        .expect("write minimal authored route");
    fs::write(
        temp.path().join("config.json"),
        serde_json::to_vec(&json!({
            "version": 1,
            "title": "Scalar Galaxy",
            "contracts": [{
                "id": "scalar",
                "label": "Scalar Galaxy API",
                "path": "scalar.yaml",
                "document_uri": "https://example.invalid/planets.openapi"
            }],
            "pages": [{"source": "reference.md", "title": "Reference", "route": "/reference/"}]
        }))
        .expect("serialize isolated input config"),
    )
    .expect("write isolated input config");

    let output = temp.path().join("output");
    let error = generate(&temp.path().join("config.json"), &output, "")
        .expect_err("the preserved source contract has an invalid nearest-resource pointer");
    let message = error.to_string();
    assert!(
        message.contains("#/paths/~1planets/get/responses/200/content/application~1json/schema"),
        "{message}"
    );
    assert!(message.contains("PaginatedResource"), "{message}");
    assert!(
        !output.exists(),
        "validation failure must leave output absent"
    );
}

#[test]
fn reference_sidebar_is_opt_in_and_groups_multi_contract_tags_without_changing_source_order() {
    let temp = TempDir::new().expect("multi-contract sidebar input root");
    let first_spec = json!({
        "openapi": "3.1.0",
        "info": {"title": "First contract", "version": "1"},
        "tags": [{"name": "records", "x-displayName": "Records", "summary": "Metadata fallback", "parent": "root"}],
        "components": {"schemas": {}},
        "paths": {
            "/first": {
                "post": {"operationId": "postFirst", "summary": "Add first", "tags": ["records", "records"], "responses": {"200": {"description": "ok"}}},
                "get": {"operationId": "getFirst", "summary": "Read first", "tags": ["records"], "responses": {"200": {"description": "ok"}}}
            },
            "/second": {
                "put": {"operationId": "putSecond", "responses": {"200": {"description": "ok"}}}
            }
        },
        "webhooks": {
            "newRecord": {"post": {"tags": ["records"], "responses": {"200": {"description": "ok"}}}},
            "namedRecord": {"post": {"summary": "Published record", "tags": ["records"], "responses": {"200": {"description": "ok"}}}}
        }
    });
    let second_spec = json!({
        "openapi": "3.1.0",
        "info": {"title": "Second contract", "version": "1"},
        "tags": [{"name": "records", "summary": "Record events"}],
        "components": {"schemas": {}},
        "paths": {
            "/third": {"get": {"operationId": "getThird", "tags": ["records"], "responses": {"200": {"description": "ok"}}}}
        }
    });
    fs::write(
        temp.path().join("first.json"),
        serde_json::to_vec(&first_spec).unwrap(),
    )
    .expect("write first spec");
    fs::write(
        temp.path().join("second.json"),
        serde_json::to_vec(&second_spec).unwrap(),
    )
    .expect("write second spec");
    fs::write(temp.path().join("reference.md"), "# Reference\n").expect("write reference page");
    let config = json!({
        "version": 1,
        "title": "Tag navigation control",
        "contracts": [
            {"id": "first", "label": "First API", "path": "first.json"},
            {"id": "second", "label": "Second API", "path": "second.json"}
        ],
        "pages": [{"source": "reference.md", "title": "Reference", "route": "/reference/"}],
        "reference": {"layout": "columns"},
        "reference_sidebar": {"overview_label": "Scalar Example", "untagged_label": "Untagged"}
    });
    let config_path = temp.path().join("config.json");
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).expect("write config");

    let output = temp.path().join("generated");
    let generated =
        generate(&config_path, &output, "/prefix").expect("generate multi-contract sidebar");
    assert!(generated.diagnostics.iter().any(|diagnostic| {
        diagnostic.pointer == "#/tags/0/parent" && diagnostic.message.contains("does not interpret")
    }));
    let sidebar: Value = serde_json::from_slice(
        &fs::read(output.join("_data/akibiyori_reference_sidebar.json")).unwrap(),
    )
    .expect("generated sidebar JSON");
    let groups = sidebar["groups"].as_array().unwrap();
    assert_eq!(
        groups
            .iter()
            .map(|group| group["title"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "First API — Records",
            "First API — Untagged",
            "Second API — Record events"
        ]
    );
    let first_links = groups[0]["links"].as_array().unwrap();
    assert_eq!(
        first_links.len(),
        4,
        "duplicate operation tags collapse within a group"
    );
    assert_eq!(first_links[0]["label"], "Read first");
    assert_eq!(first_links[1]["label"], "Add first");
    assert_eq!(first_links[0]["href"], "/prefix/reference/getFirst/");
    assert_eq!(first_links[2]["label"], "New Record");
    assert_eq!(
        first_links[2]["href"],
        "/prefix/reference/webhook-newRecord-post/"
    );
    assert_eq!(first_links[2]["title"], "newRecord");
    assert!(
        first_links[2]["accessible_label"]
            .as_str()
            .unwrap()
            .contains("newRecord")
    );
    assert_eq!(
        first_links[3]["label"], "Published record",
        "supplied webhook summary wins"
    );
    assert_eq!(groups[1]["links"][0]["label"], "putSecond");
    assert_eq!(groups[2]["links"][0]["label"], "getThird");
    assert_eq!(sidebar["overview"]["href"], "/prefix/reference/");

    let index = generated_source(&output, "/reference/operations/");
    assert!(index.find("postFirst").unwrap() < index.find("getFirst").unwrap());
    let reference = generated_source(&output, "/reference/");
    assert!(reference.contains("reference_sidebar: true"));
    let generated_new_record = generated_source(&output, "/reference/webhook-newRecord-post/");
    assert!(generated_new_record.contains("title: \"New Record\""));
    assert!(generated_new_record.contains("<h1 class=\"operation-title\">New Record</h1>"));
    let generated_named_record = generated_source(&output, "/reference/webhook-namedRecord-post/");
    assert!(generated_named_record.contains("title: \"Published record\""));
    assert!(generated_named_record.contains("<h1 class=\"operation-title\">Published record</h1>"));
    let generated_path_title = generated_source(&output, "/reference/getFirst/");
    assert!(generated_path_title.contains("<h1 class=\"operation-title\">Read first</h1>"));
    let generated_path_id_fallback = generated_source(&output, "/reference/putSecond/");
    assert!(generated_path_id_fallback.contains("<h1 class=\"operation-title\">putSecond</h1>"));

    let default_config = synthetic_config(
        &temp.path().join("default-input"),
        &json!({"openapi":"3.0.0", "info":{"title":"Default", "version":"1"}, "components":{"schemas":{}}, "paths":{}}),
        "# Default\n",
        "/reference/",
    );
    let default_output = temp.path().join("default-generated");
    generate(&default_config, &default_output, "").expect("generate without opt-in");
    assert!(
        !default_output
            .join("_data/akibiyori_reference_sidebar.json")
            .exists()
    );
    assert!(!generated_source(&default_output, "/reference/").contains("reference_sidebar: true"));

    let mut explicit_flat_config = config.clone();
    explicit_flat_config["reference_sidebar"]["presentation"] = json!("flat");
    let explicit_flat_config_path = temp.path().join("explicit-flat.json");
    fs::write(
        &explicit_flat_config_path,
        serde_json::to_vec_pretty(&explicit_flat_config).unwrap(),
    )
    .expect("write explicit flat config");
    let explicit_flat_output = temp.path().join("explicit-flat-generated");
    generate(&explicit_flat_config_path, &explicit_flat_output, "/prefix")
        .expect("generate explicit flat sidebar");
    assert_eq!(
        fs::read(explicit_flat_output.join("_data/akibiyori_reference_sidebar.json")).unwrap(),
        fs::read(output.join("_data/akibiyori_reference_sidebar.json")).unwrap(),
        "explicit flat data preserves the legacy representation"
    );
    assert_eq!(
        generated_source(&explicit_flat_output, "/reference/"),
        generated_source(&output, "/reference/"),
        "explicit flat source preserves the legacy template marker"
    );
}

#[test]
fn contract_accordion_preserves_contract_tag_and_operation_hierarchy_in_native_output() {
    let temp = TempDir::new().expect("accordion fixture root");
    let first_spec = json!({
        "openapi": "3.1.0",
        "info": {"title": "First contract", "version": "1"},
        "tags": [
            {"name": "records", "x-displayName": "Records <v1> & {{ 7 }}"},
            {"name": "record-events", "x-displayName": "Records <v1> & {{ 7 }}"}
        ],
        "components": {"schemas": {}},
        "paths": {
            "/records": {
                "get": {"operationId": "listRecords", "summary": "List records", "tags": ["records", "record-events", "records"], "responses": {"200": {"description": "ok"}}},
                "post": {"operationId": "createRecord", "summary": "Create {{ 7 }} <record> &", "tags": ["records"], "responses": {"201": {"description": "created"}}},
                "put": {"operationId": "replaceRecord", "summary": "Replace record", "responses": {"200": {"description": "ok"}}}
            }
        },
        "webhooks": {
            "recordHook": {"post": {"tags": ["records"], "responses": {"200": {"description": "ok"}}}}
        }
    });
    let second_spec = json!({
        "openapi": "3.1.0",
        "info": {"title": "Second contract", "version": "1"},
        "tags": [{"name": "records", "x-displayName": "Records <v1> & {{ 7 }}"}],
        "components": {"schemas": {}},
        "paths": {
            "/events": {
                "get": {"operationId": "listEvents", "summary": "List events", "tags": ["records"], "responses": {"200": {"description": "ok"}}
                }
            }
        }
    });
    let empty_spec = json!({
        "openapi": "3.1.0",
        "info": {"title": "Empty contract", "version": "1"},
        "components": {"schemas": {}},
        "paths": {}
    });
    for (name, spec) in [
        ("first.json", first_spec),
        ("second.json", second_spec),
        ("empty.json", empty_spec),
    ] {
        fs::write(temp.path().join(name), serde_json::to_vec(&spec).unwrap())
            .expect("write contract fixture");
    }
    fs::write(temp.path().join("reference.md"), "# Reference\n").expect("write reference page");
    let config = json!({
        "version": 1,
        "title": "Accordion fixture",
        "contracts": [
            {"id": "first", "label": "First <API> & {{ 7 }}", "path": "first.json"},
            {"id": "second", "label": "Second API", "path": "second.json"},
            {"id": "empty", "label": "Empty API", "path": "empty.json"}
        ],
        "pages": [{"source": "reference.md", "title": "Reference", "route": "/reference/"}],
        "sidebar_sections": [{"label": "Service handbook", "href": "/reference/"}],
        "reference_sidebar": {
            "overview_label": "API overview",
            "untagged_label": "Untagged operations",
            "presentation": "contract-accordion"
        }
    });
    let config_path = temp.path().join("config.json");
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap())
        .expect("write accordion config");

    let generated_root = temp.path().join("generated-root");
    generate(&config_path, &generated_root, "").expect("generate root accordion data");
    let sidebar: Value = serde_json::from_slice(
        &fs::read(generated_root.join("_data/akibiyori_reference_sidebar.json")).unwrap(),
    )
    .expect("parse root accordion data");
    assert_eq!(sidebar["groups"], json!([]));
    assert_eq!(sidebar["section"]["title"], "Service handbook");
    assert_eq!(sidebar["section"]["models"]["href"], "/reference/models/");
    assert_eq!(sidebar["section"]["multiple_contracts"], true);
    let contracts = sidebar["contracts"].as_array().unwrap();
    assert_eq!(contracts.len(), 2, "the empty contract is omitted");
    assert_eq!(contracts[0]["title"], "First <API> & {{ 7 }}");
    assert_eq!(contracts[1]["title"], "Second API");
    let first_groups = contracts[0]["groups"].as_array().unwrap();
    assert_eq!(
        first_groups
            .iter()
            .map(|group| group["title"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "Records <v1> & {{ 7 }}",
            "Records <v1> & {{ 7 }}",
            "Untagged operations"
        ]
    );
    assert_eq!(first_groups[0]["links"].as_array().unwrap().len(), 3);
    assert_eq!(first_groups[1]["links"].as_array().unwrap().len(), 1);
    assert_eq!(
        first_groups[2]["links"][0]["href"],
        "/reference/replaceRecord/"
    );
    assert_eq!(
        first_groups[0]["links"][0]["href"],
        "/reference/listRecords/"
    );
    assert_eq!(
        first_groups[1]["links"][0]["href"],
        "/reference/listRecords/"
    );
    assert_eq!(
        first_groups[0]["links"][2]["href"],
        "/reference/webhook-recordHook-post/"
    );
    assert_eq!(first_groups[0]["links"][2]["badge"]["kind"], "webhook");
    assert!(
        first_groups[0]["links"][2]["accessible_label"]
            .as_str()
            .unwrap()
            .contains("recordHook")
    );
    assert_eq!(
        contracts[1]["groups"][0]["links"][0]["href"],
        "/reference/listEvents/"
    );

    let mut root_options = BuildOptions::new(&config_path, temp.path().join("native-root"));
    root_options.cobalt = native_program("COBALT", "cobalt");
    root_options.pagefind = native_program("PAGEFIND", "pagefind");
    let root = build(&root_options).expect("real root Cobalt and Pagefind accordion build");
    let root_html = fs::read_to_string(root.served_dir.join("reference/index.html"))
        .expect("root rendered accordion");
    assert_native_accordion_markup(
        &root_html,
        "",
        Some("Service handbook"),
        "First <API> & {{ 7 }}",
        &[
            (
                "Records <v1> & {{ 7 }}",
                &["listRecords", "createRecord", "webhook-recordHook-post"],
            ),
            ("Records <v1> & {{ 7 }}", &["listRecords"]),
            ("Untagged operations", &["replaceRecord"]),
        ],
    );
    assert!(root_html.contains(
        "<span class=\"reference-nav-label\">Create {{ 7 }} &lt;record&gt; &amp;</span>"
    ));
    assert!(root_html.contains("<span class=\"reference-nav-badge webhook\">Webhook</span>"));
    assert_native_accordion_markup(
        &root_html,
        "",
        Some("Service handbook"),
        "Second API",
        &[("Records <v1> & {{ 7 }}", &["listEvents"])],
    );
    assert!(
        root_html
            .find("<h3 class=\"reference-contract-heading\">First &lt;API&gt; &amp; {{ 7 }}</h3>")
            .unwrap()
            < root_html
                .find("<h3 class=\"reference-contract-heading\">Second API</h3>")
                .unwrap()
    );

    let mut prefix_options = BuildOptions::new(&config_path, temp.path().join("native-prefix"));
    prefix_options.base_path = "/catalog".to_owned();
    prefix_options.cobalt = native_program("COBALT", "cobalt");
    prefix_options.pagefind = native_program("PAGEFIND", "pagefind");
    let prefix = build(&prefix_options).expect("real prefixed Cobalt and Pagefind accordion build");
    let prefix_html = fs::read_to_string(prefix.served_dir.join("reference/index.html"))
        .expect("prefixed rendered accordion");
    assert_native_accordion_markup(
        &prefix_html,
        "/catalog",
        Some("Service handbook"),
        "First <API> & {{ 7 }}",
        &[
            (
                "Records <v1> & {{ 7 }}",
                &["listRecords", "createRecord", "webhook-recordHook-post"],
            ),
            ("Records <v1> & {{ 7 }}", &["listRecords"]),
            ("Untagged operations", &["replaceRecord"]),
        ],
    );
    assert!(prefix_html.contains(
        "<span class=\"reference-nav-label\">Create {{ 7 }} &lt;record&gt; &amp;</span>"
    ));
    assert!(prefix_html.contains("<span class=\"reference-nav-badge webhook\">Webhook</span>"));
    assert_native_accordion_markup(
        &prefix_html,
        "/catalog",
        Some("Service handbook"),
        "Second API",
        &[("Records <v1> & {{ 7 }}", &["listEvents"])],
    );

    let mut legacy = config.clone();
    legacy.as_object_mut().unwrap().remove("sidebar_sections");
    let legacy_path = temp.path().join("legacy.json");
    fs::write(&legacy_path, serde_json::to_vec_pretty(&legacy).unwrap())
        .expect("write no-section legacy config");
    for (base_path, name) in [("", "legacy-root"), ("/catalog", "legacy-prefix")] {
        let mut options = BuildOptions::new(&legacy_path, temp.path().join(name));
        options.base_path = base_path.to_owned();
        options.cobalt = native_program("COBALT", "cobalt");
        options.pagefind = native_program("PAGEFIND", "pagefind");
        let built = build(&options).expect("real legacy root/prefix Cobalt and Pagefind build");
        let data: Value = serde_json::from_slice(
            &fs::read(
                built
                    .source_dir
                    .join("_data/akibiyori_reference_sidebar.json"),
            )
            .expect("legacy sidebar data"),
        )
        .expect("legacy sidebar JSON");
        assert!(data.get("section").is_none());
        let html = fs::read_to_string(built.served_dir.join("reference/index.html"))
            .expect("legacy native reference page");
        assert_native_accordion_markup(
            &html,
            base_path,
            None,
            "First <API> & {{ 7 }}",
            &[
                (
                    "Records <v1> & {{ 7 }}",
                    &["listRecords", "createRecord", "webhook-recordHook-post"],
                ),
                ("Records <v1> & {{ 7 }}", &["listRecords"]),
                ("Untagged operations", &["replaceRecord"]),
            ],
        );
        assert_native_accordion_markup(
            &html,
            base_path,
            None,
            "Second API",
            &[("Records <v1> & {{ 7 }}", &["listEvents"])],
        );
        assert!(html.contains("<span class=\"reference-nav-badge webhook\">Webhook</span>"));
    }

    let mut one_visible = config.clone();
    one_visible["contracts"] = json!([
        config["contracts"][0].clone(),
        config["contracts"][2].clone()
    ]);
    let one_visible_path = temp.path().join("one-visible.json");
    fs::write(
        &one_visible_path,
        serde_json::to_vec_pretty(&one_visible).unwrap(),
    )
    .expect("write one-visible-contract config");
    for (base_path, name) in [("", "one-visible-root"), ("/catalog", "one-visible-prefix")] {
        let mut options = BuildOptions::new(&one_visible_path, temp.path().join(name));
        options.base_path = base_path.to_owned();
        options.cobalt = native_program("COBALT", "cobalt");
        options.pagefind = native_program("PAGEFIND", "pagefind");
        let built = build(&options).expect("real one-visible-contract native build");
        let data: Value = serde_json::from_slice(
            &fs::read(
                built
                    .source_dir
                    .join("_data/akibiyori_reference_sidebar.json"),
            )
            .expect("one-visible sidebar data"),
        )
        .expect("one-visible sidebar JSON");
        assert_eq!(data["section"]["title"], "Service handbook");
        assert_eq!(data["section"]["multiple_contracts"], false);
        assert_eq!(data["contracts"].as_array().unwrap().len(), 1);
        assert_eq!(data["contracts"][0]["title"], "First <API> & {{ 7 }}");
        let html = fs::read_to_string(built.served_dir.join("reference/index.html"))
            .expect("one-visible native reference page");
        let nav = html
            .split("<nav class=\"reference-generated-nav\"")
            .nth(1)
            .and_then(|nav| nav.split("</nav>").next())
            .expect("one-visible reference navigation");
        assert!(nav.contains("<h2 class=\"reference-section-heading\">Service handbook</h2>"));
        assert!(!nav.contains("reference-contract-heading"));
        assert_eq!(
            nav.matches("<details class=\"reference-tag-group\"")
                .count(),
            data["contracts"][0]["groups"].as_array().unwrap().len()
        );
        assert!(nav.contains(&format!(
            "class=\"reference-nav-models\" href=\"{base_path}/reference/models/\">Models</a>"
        )));
        assert!(nav.contains(&format!("href=\"{base_path}/reference/listRecords/\"")));
    }

    let mut single = config.clone();
    single["contracts"] = json!([config["contracts"][0].clone()]);
    let single_path = temp.path().join("single.json");
    fs::write(&single_path, serde_json::to_vec_pretty(&single).unwrap())
        .expect("write single-contract config");
    let single_output = temp.path().join("single-output");
    generate(&single_path, &single_output, "").expect("generate single-contract accordion");
    let single_sidebar: Value = serde_json::from_slice(
        &fs::read(single_output.join("_data/akibiyori_reference_sidebar.json")).unwrap(),
    )
    .expect("single-contract sidebar");
    assert_eq!(single_sidebar["contracts"].as_array().unwrap().len(), 1);
    assert_eq!(
        single_sidebar["contracts"][0]["title"],
        "First <API> & {{ 7 }}"
    );
    assert_eq!(
        single_sidebar["contracts"][0]["groups"][0]["title"],
        "Records <v1> & {{ 7 }}"
    );

    let mut only_empty = config;
    only_empty["contracts"] = json!([only_empty["contracts"][2].clone()]);
    let empty_path = temp.path().join("only-empty.json");
    fs::write(&empty_path, serde_json::to_vec_pretty(&only_empty).unwrap())
        .expect("write empty-only config");
    let empty_output = temp.path().join("empty-output");
    generate(&empty_path, &empty_output, "").expect("generate empty-only accordion");
    let empty_sidebar: Value = serde_json::from_slice(
        &fs::read(empty_output.join("_data/akibiyori_reference_sidebar.json")).unwrap(),
    )
    .expect("empty-only sidebar");
    assert!(empty_sidebar.get("contracts").is_none());
}

fn assert_native_accordion_markup(
    html: &str,
    base_path: &str,
    section_title: Option<&str>,
    contract_title: &str,
    expected_groups: &[(&str, &[&str])],
) {
    let escaped_contract = contract_title
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let nav = html
        .split("<nav class=\"reference-generated-nav\"")
        .nth(1)
        .and_then(|nav| nav.split("</nav>").next())
        .expect("native reference navigation");
    let contract_heading = match section_title {
        Some(title) => {
            assert!(nav.contains(&format!(
                "<h2 class=\"reference-section-heading\">{title}</h2>"
            )));
            assert!(html.contains(&format!(
                "<h3 class=\"reference-contract-heading\">{escaped_contract}</h3>"
            )));
            let overview = nav.find("class=\"reference-nav-overview\"").unwrap();
            let models = nav.find("class=\"reference-nav-models\"").unwrap();
            let tags = nav.find("class=\"reference-tag-group\"").unwrap();
            assert!(overview < models && models < tags);
            assert!(nav.contains(&format!(
                "class=\"reference-nav-models\" href=\"{base_path}/reference/models/\">Models</a>"
            )));
            format!("<h3 class=\"reference-contract-heading\">{escaped_contract}</h3>")
        }
        None => {
            assert!(!nav.contains("reference-section-heading"));
            assert!(!nav.contains("reference-nav-models"));
            assert!(html.contains(&format!(
                "<h2 class=\"reference-contract-heading\">{escaped_contract}</h2>"
            )));
            format!("<h2 class=\"reference-contract-heading\">{escaped_contract}</h2>")
        }
    };
    let contract_marker =
        format!("<section class=\"reference-contract-section\">{contract_heading}");
    let contract = nav
        .split(&contract_marker)
        .nth(1)
        .and_then(|section| section.split("</section>").next())
        .expect("native contract section owns its tag groups");
    let details = contract
        .split("<details class=\"reference-tag-group\" data-reference-tag-group>")
        .skip(1)
        .map(|group| group.split("</details>").next().expect("closed tag group"))
        .collect::<Vec<_>>();
    assert_eq!(
        details.len(),
        expected_groups.len(),
        "tag groups are nested under the correct contract"
    );
    for (details, (expected_title, expected_operations)) in details.iter().zip(expected_groups) {
        let escaped_title = expected_title
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        assert!(details.starts_with(&format!(
            "<summary class=\"reference-tag-summary\">{escaped_title}</summary>"
        )));
        let hrefs = details
            .split("href=\"")
            .skip(1)
            .map(|href| href.split('"').next().expect("closed href"))
            .filter(|href| href.contains("/reference/"))
            .collect::<Vec<_>>();
        let expected_hrefs = expected_operations
            .iter()
            .map(|operation| format!("{base_path}/reference/{operation}/"))
            .collect::<Vec<_>>();
        assert_eq!(hrefs, expected_hrefs, "ordered group membership");
    }
    assert!(!html.contains("<section class=\"reference-nav-group\">"));
}

#[test]
fn compact_field_anchors_distinguish_shared_status_and_branch_occurrences_deterministically() {
    let temp = TempDir::new().expect("field occurrence input root");
    let spec = json!({
        "openapi": "3.1.0",
        "info": {"title": "Repeated schema occurrences", "version": "1"},
        "paths": {
            "/records": {
                "get": {
                    "operationId": "readRecords",
                    "responses": {
                        "200": {"$ref": "#/components/responses/Shared"},
                        "201": {"$ref": "#/components/responses/Shared"}
                    }
                }
            }
        },
        "components": {
            "schemas": {
                "Branch": {"type": "object", "properties": {"name": {"type": "string"}}},
                "Thing": {"anyOf": [{"$ref": "#/components/schemas/Branch"}, {"$ref": "#/components/schemas/Branch"}]}
            },
            "responses": {
                "Shared": {
                    "description": "same schema for both statuses",
                    "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Thing"}}}
                }
            }
        }
    });
    let config = synthetic_config(
        &temp.path().join("input"),
        &spec,
        "# Reference\n",
        "/reference/",
    );
    let mut config_data: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    config_data["reference"] = json!({"layout":"columns"});
    fs::write(&config, serde_json::to_vec_pretty(&config_data).unwrap()).unwrap();

    let first_output = temp.path().join("first-output");
    let second_output = temp.path().join("second-output");
    generate(&config, &first_output, "").expect("generate first occurrence set");
    generate(&config, &second_output, "").expect("generate second occurrence set");
    let first = generated_source(&first_output, "/reference/readRecords/");
    let second = generated_source(&second_output, "/reference/readRecords/");
    assert_eq!(
        first, second,
        "field identities are deterministic across builds"
    );
    let branch_field_ids = first
        .split("<section class=\"property-card\"")
        .skip(1)
        .filter(|card| card.contains("data-property-name=\"name\""))
        .map(|card| {
            card.split("id=\"api-field-")
                .nth(1)
                .expect("context-qualified field id")
                .split('\"')
                .next()
                .unwrap()
                .to_owned()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        branch_field_ids.len(),
        4,
        "two branches across two statuses"
    );
    assert_eq!(
        branch_field_ids.iter().collect::<BTreeSet<_>>().len(),
        branch_field_ids.len(),
        "shared source pointers retain distinct branch and status identities"
    );
    for id in branch_field_ids {
        assert!(first.contains(&format!("href=\"#api-field-{id}\"")));
    }
}

#[test]
fn reference_sidebar_configuration_rejects_empty_labels_and_unknown_fields() {
    let temp = TempDir::new().expect("sidebar config validation root");
    let spec = json!({
        "openapi": "3.0.0",
        "info": {"title": "Config validation", "version": "1"},
        "components": {"schemas": {}},
        "paths": {}
    });
    let base = synthetic_config(
        &temp.path().join("input"),
        &spec,
        "# Reference\n",
        "/reference/",
    );
    let base_value: Value = serde_json::from_slice(&fs::read(&base).unwrap()).unwrap();
    for (label, options) in [
        ("overview", json!({"overview_label":"  "})),
        (
            "untagged",
            json!({"overview_label":"API", "untagged_label":""}),
        ),
        (
            "unknown",
            json!({"overview_label":"API", "unexpected":true}),
        ),
        (
            "presentation-null",
            json!({"overview_label":"API", "presentation":null}),
        ),
        (
            "presentation-unknown",
            json!({"overview_label":"API", "presentation":"nested"}),
        ),
        (
            "presentation-type",
            json!({"overview_label":"API", "presentation":true}),
        ),
    ] {
        let mut config = base_value.clone();
        config["reference_sidebar"] = options;
        let path = temp.path().join(format!("{label}.json"));
        fs::write(&path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
        let output = temp.path().join(format!("{label}-output"));
        assert!(
            generate(&path, &output, "").is_err(),
            "invalid {label} setting must fail before generation"
        );
        assert!(
            !output.exists(),
            "invalid {label} setting creates no output"
        );
    }
}

#[test]
fn real_native_planets_builds_render_both_dynamic_media_and_all_source_routes() {
    let temp = TempDir::new().expect("Planets build temp root");
    let config = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/planets.json");
    let mut options = BuildOptions::new(&config, temp.path().join("root-build"));
    options.cobalt = native_program("COBALT", "cobalt");
    options.pagefind = native_program("PAGEFIND", "pagefind");
    let root = build(&options).expect("actual root Cobalt and Pagefind Planets build");
    assert_eq!(root.generation.authored_pages, 5);
    assert_eq!(root.generation.operation_pages, 11);
    assert_eq!(root.generation.model_pages, 15);
    let overview = fs::read_to_string(root.served_dir.join("reference/index.html"))
        .expect("rendered Planets reference overview");
    assert_eq!(overview.matches("<h1>").count(), 1);
    assert!(overview.contains("<h1>Scalar Galaxy API reference</h1>"));
    assert!(overview.contains("ten HTTP path operations, one <code>newPlanet</code> webhook"));
    assert!(overview.contains("fifteen named models"));
    assert!(overview.contains("four documented reference-value corrections"));
    assert!(overview.contains("reference-generated-nav"));
    assert!(overview.contains("<h2 class=\"reference-section-heading\">API Reference</h2>"));
    assert!(overview.contains("class=\"reference-nav-overview\""));
    assert!(overview.contains("class=\"reference-nav-models\""));
    assert!(overview.contains("href=\"operations/\">operations</a>"));
    assert!(overview.contains("href=\"models/\">models</a>"));
    assert!(overview.contains("schema source sections display the parsed JSON representation"));
    assert!(overview.contains("href=\"../docs/\">Scalar Galaxy Documentation overview</a>"));
    assert!(overview.contains("href=\"../docs/reading-the-galaxy/\">Reading guide</a>"));
    assert!(!overview.contains("Observatory Catalog"));
    assert!(!overview.contains("It is not a copy of Fumadocs"));
    assert!(assert_model_field_links_resolve(&root.served_dir, "") >= 2);
    for contents in file_map(&root.source_dir).values() {
        let text = String::from_utf8_lossy(contents);
        assert!(
            !text.contains("file://"),
            "local absolute file URI leaked into generated source"
        );
        assert!(
            !text.contains("/Users/"),
            "local absolute path leaked into generated source"
        );
    }

    let manifest: Value = serde_json::from_slice(
        &fs::read(root.source_dir.join("_data/akibiyori-manifest.json"))
            .expect("Planets route manifest"),
    )
    .expect("valid route manifest JSON");
    assert_eq!(manifest["operation_routes"].as_object().unwrap().len(), 11);
    assert_eq!(manifest["model_routes"].as_object().unwrap().len(), 15);
    for (route, heading) in [
        ("/docs/", "Scalar Galaxy"),
        ("/docs/reading-the-galaxy/", "Read the Galaxy contract"),
    ] {
        assert!(
            manifest["authored_routes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|authored| authored == route)
        );
        let html_path = if route == "/docs/" {
            "docs/index.html"
        } else {
            "docs/reading-the-galaxy/index.html"
        };
        let html = fs::read_to_string(root.served_dir.join(html_path))
            .unwrap_or_else(|error| panic!("read generated Galaxy page {route}: {error}"));
        assert!(html.contains(&format!("<h1>{heading}</h1>")));
    }
    let galaxy_overview = fs::read_to_string(root.served_dir.join("docs/index.html"))
        .expect("native Galaxy Documentation overview");
    assert!(galaxy_overview.contains("<h2>Documentation</h2>"));
    assert!(galaxy_overview.contains("<h2>Upstream specimen</h2>"));
    assert!(galaxy_overview.contains("href=\"reading-the-galaxy/\">reading guide</a>"));
    assert!(galaxy_overview.contains("href=\"../reference/\">Scalar Galaxy API reference</a>"));
    assert!(galaxy_overview.contains("href=\"../\">upstream Fumadocs Quick Start</a>"));
    assert!(galaxy_overview.contains("href=\"what-is-fumadocs/\">What is Fumadocs</a>"));
    let galaxy_guide =
        fs::read_to_string(root.served_dir.join("docs/reading-the-galaxy/index.html"))
            .expect("native Galaxy contract guide");
    for href in [
        "../../reference/getPlanet/",
        "../../reference/getAllData/",
        "../../reference/models/scalar/Planet/",
        "../../reference/models/scalar/PaginatedResource/",
    ] {
        assert!(galaxy_guide.contains(&format!("href=\"{href}\"")));
    }
    assert!(galaxy_guide.contains("application/json"));
    assert!(galaxy_guide.contains("application/xml"));
    assert!(galaxy_guide.contains("four response-reference values"));
    assert!(manifest["operation_routes"]["webhook-newPlanet-post"].is_string());
    let webhook = fs::read_to_string(
        root.served_dir
            .join("reference/webhook-newPlanet-post/index.html"),
    )
    .expect("native bodyless webhook operation page");
    let webhook_source = generated_source(&root.source_dir, "/reference/webhook-newPlanet-post/");
    assert!(webhook_source.contains("title: \"New Planet\""));
    assert!(webhook.contains("<h1 class=\"operation-title\">New Planet</h1>"));
    assert!(!webhook.contains("<h1 class=\"operation-title\">webhook-newPlanet-post</h1>"));
    assert!(webhook.contains("Return a 200 status to indicate that the data was received"));
    assert!(!webhook.contains("response-examples"));
    let reference_sidebar: Value = serde_json::from_slice(
        &fs::read(
            root.source_dir
                .join("_data/akibiyori_reference_sidebar.json"),
        )
        .expect("generated reference sidebar data"),
    )
    .expect("reference sidebar JSON");
    assert_eq!(reference_sidebar["groups"], json!([]));
    let sidebar_contracts = reference_sidebar["contracts"].as_array().unwrap();
    assert_eq!(sidebar_contracts.len(), 1);
    assert_eq!(sidebar_contracts[0]["title"], "Scalar Galaxy API");
    let sidebar_groups = sidebar_contracts[0]["groups"].as_array().unwrap();
    assert_eq!(
        sidebar_groups
            .iter()
            .map(|group| group["title"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["Planets", "Celestial Bodies", "Authentication"]
    );
    let planet_links = sidebar_groups[0]["links"].as_array().unwrap();
    assert_eq!(planet_links.len(), 7);
    assert_eq!(planet_links[0]["label"], "Get all planets");
    assert_eq!(planet_links[1]["label"], "Create a planet");
    assert_eq!(planet_links[3]["label"], "Delete a planet");
    assert_eq!(planet_links[4]["label"], "Update a planet");
    assert_eq!(planet_links[6]["label"], "New Planet");
    assert_eq!(
        planet_links[6]["href"],
        "/reference/webhook-newPlanet-post/"
    );
    assert!(
        planet_links[6]["accessible_label"]
            .as_str()
            .unwrap()
            .contains("newPlanet")
    );
    assert_eq!(reference_sidebar["section"]["title"], "API Reference");
    assert_eq!(reference_sidebar["overview"]["label"], "Overview");
    let guide =
        fs::read_to_string(root.served_dir.join("index.html")).expect("ordinary guide page");
    assert!(guide.contains("class=\"sidebar-group\""));
    assert!(!guide.contains("reference-generated-nav"));

    let get_route = manifest["content_source_files"]["/reference/getAllData/"]
        .as_str()
        .expect("GET /planets content mapping");
    let get_source = fs::read_to_string(root.source_dir.join(get_route))
        .expect("generated GET /planets content");
    assert!(
        get_source.contains("https://example.invalid/planets.openapi#/components/schemas/Planet")
    );
    assert!(get_source.contains("https://galaxy.scalar.com/schemas/PaginatedResource"));
    assert!(get_source.contains("Dynamic binding: <code>#itemType</code>"));
    assert!(get_source.contains("application~1json/schema/$defs/itemType"));
    assert!(get_source.contains("application~1xml/schema/$defs/itemType"));
    assert!(get_source.contains("<h5>properties: <code>id</code></h5>"));
    assert!(get_source.contains("<h5>properties: <code>habitabilityIndex</code></h5>"));

    let get_token_html = fs::read_to_string(root.served_dir.join("reference/getToken/index.html"))
        .expect("native getToken operation page");
    let retry_after_response = response_panel(&get_token_html, "429");
    assert!(retry_after_response.contains("class=\"response-contract-source\""));
    assert!(retry_after_response.contains("#/components/responses/TooManyRequests"));
    assert!(retry_after_response.contains("Retry-After"));
    assert!(retry_after_response.contains("The number of seconds to wait before retrying"));
    assert!(retry_after_response.contains("&quot;type&quot;: &quot;integer&quot;"));
    assert!(retry_after_response.contains("&quot;example&quot;: 60"));

    let upload_html = fs::read_to_string(root.served_dir.join("reference/uploadImage/index.html"))
        .expect("native uploadImage operation page");
    let cache_control_response = response_panel(&upload_html, "200");
    assert!(cache_control_response.contains("class=\"response-contract-source\""));
    assert!(cache_control_response.contains("#/components/responses/ImageUploaded"));
    assert!(cache_control_response.contains("X-Cache-Control"));
    assert!(cache_control_response.contains("#/components/headers/X-Cache-Control"));
    assert!(cache_control_response.contains("Cache control directives"));
    assert!(cache_control_response.contains("&quot;type&quot;: &quot;string&quot;"));
    assert!(
        cache_control_response.contains("&quot;example&quot;: &quot;max-age=3600, public&quot;")
    );

    let create_html = fs::read_to_string(root.served_dir.join("reference/createPlanet/index.html"))
        .expect("native Create operation page");
    let create_celestial_html = fs::read_to_string(
        root.served_dir
            .join("reference/createCelestialBody/index.html"),
    )
    .expect("native Create Celestial Body operation page");
    let planet_model = fs::read_to_string(
        root.served_dir
            .join("reference/models/scalar/Planet/index.html"),
    )
    .expect("native Planet model page");
    assert!(planet_model.contains("<summary>Standalone model source</summary>"));
    assert!(planet_model.contains("<dt>Contract ID</dt>"));
    assert!(planet_model.contains("<summary>Nested schema source</summary>"));
    assert_eq!(
        planet_model.matches("<dt>Contract ID</dt>").count(),
        planet_model
            .matches("<details class=\"schema-source-details\"")
            .count(),
        "standalone schema drawers retain their source contract context"
    );
    let temperature_heading = heading_id(&planet_model, "physicalProperties.temperature");
    assert!(create_celestial_html.contains(&format!(
        "href=\"/reference/models/scalar/Planet/#{temperature_heading}\""
    )));
    assert!(
        create_html.contains("<div class=\"operation-body prose flex-1 text-fd-foreground/90\">")
    );
    assert!(create_html.contains("<div class=\"operation-columns text-sm @container\">"));
    assert!(
        create_html
            .contains("<span class=\"method text-blue-400\">POST</span><code>/planets</code>")
    );
    assert!(create_html.contains("<h1 class=\"operation-title\">Create a planet</h1>"));
    assert!(
        create_html.find("operation-title").unwrap()
            < create_html.find("operation-columns").unwrap()
    );
    assert!(create_html.contains(
        "<li><a href=\"/reference/\">API Reference</a></li><li aria-current=\"page\">Create a planet</li>"
    ));
    assert!(create_html.contains("Example Request"));
    assert!(create_html.contains("Example Response"));
    assert!(
        create_html.contains(
            "<summary class=\"example-origin-badge\" data-example-origin>Derived</summary>"
        )
    );
    assert!(create_html.contains("first declared authorization alternative"));
    assert!(create_html.contains("&lt;token&gt;"));
    assert!(create_html.contains("<summary>Source details</summary>"));
    assert!(!create_html.contains("class=\"example-note\""));
    assert!(create_html.contains("data-choice-label=\"openIdConnect\""));
    let source_start = create_html
        .rfind("<details class=\"operation-source\" data-openapi-details>")
        .expect("closed operation source disclosure");
    let source_end = source_start
        + create_html[source_start..]
            .find("</details>")
            .expect("closed operation source disclosure end")
        + "</details>".len();
    let operation_source = &create_html[source_start..source_end];
    assert!(operation_source.contains("<figcaption>Operation JSON "));
    assert!(operation_source.contains("&quot;x-post-response&quot;"));
    assert!(operation_source.contains("&quot;callbacks&quot;"));
    assert!(operation_source.contains("&quot;headers&quot;"));
    assert!(create_html.contains("data-property-filter disabled"));
    assert!(create_html.contains("data-property-name=\"id\""));
    assert!(create_html.contains("data-property-name=\"name\""));
    let anchor_ids = create_html
        .split("id=\"api-field-")
        .skip(1)
        .map(|tail| format!("api-field-{}", tail.split('\"').next().unwrap()))
        .collect::<Vec<_>>();
    let permalink_ids = create_html
        .split("href=\"#api-field-")
        .skip(1)
        .map(|tail| format!("api-field-{}", tail.split('\"').next().unwrap()))
        .collect::<Vec<_>>();
    assert!(
        !anchor_ids.is_empty(),
        "operation fields have context anchors"
    );
    assert_eq!(anchor_ids.len(), permalink_ids.len());
    assert_eq!(
        anchor_ids.iter().collect::<BTreeSet<_>>().len(),
        anchor_ids.len(),
        "different occurrences get distinct fragments"
    );
    assert!(anchor_ids.iter().all(|id| {
        create_html.contains(&format!("id=\"{id}\" tabindex=\"-1\" data-generated-field"))
    }));
    assert!(create_html.contains("aria-label=\"Permalink to id\""));
    assert!(
        create_html.contains("data-property-name=\"id\"")
            && create_html.matches("data-property-name=\"id\"").count() > 1
    );
    assert!(create_html.contains(
        "<code class=\"property-name\">id<span class=\"property-requirement required\">*</span></code>"
    ));
    assert!(create_html.contains(
        "<code class=\"property-name\">description<span class=\"property-requirement optional\">?</span></code>"
    ));
    assert!(create_html.contains("data-media-select disabled"));
    assert!(create_html.contains("data-example-select disabled"));
    assert!(create_html.contains("application/json"));
    assert!(create_html.contains("application/xml"));
    assert!(create_html.contains(
        "class=\"c-string c-quoted c-double c-json\"><span class=\"c-punctuation c-definition c-string c-begin c-json\">&quot;</span>id<span class=\"c-punctuation c-definition c-string c-end c-json\">&quot;</span></span>"
    ));
    assert!(create_html.contains(
        "class=\"c-meta c-structure c-dictionary c-value c-json\"><span class=\"c-punctuation c-separator c-dictionary c-key-value c-json\">:</span> <span class=\"c-string c-quoted c-double c-json\"><span class=\"c-punctuation c-definition c-string c-begin c-json\">&quot;</span>Mars<span class=\"c-punctuation c-definition c-string c-end c-json\">&quot;</span></span>"
    ));
    assert!(create_html.contains(
        "class=\"c-meta c-structure c-dictionary c-value c-json\"><span class=\"c-punctuation c-separator c-dictionary c-key-value c-json\">:</span> <span class=\"c-constant c-numeric c-json\">1</span>"
    ));
    assert!(create_html.contains("XML example unavailable"));
    assert!(create_html.contains("this reader does not invent XML from a JSON schema"));
    let callbacks_start = create_html
        .find("<section class=\"operation-section callback-readers\">")
        .expect("source callback reader section after responses");
    let callbacks_end = create_html
        .find("<section class=\"operation-section\"><h2>Operation source</h2>")
        .expect("parent operation source section after callback readers");
    let callbacks = &create_html[callbacks_start..callbacks_end];
    let callback_names = ["planetCreated", "planetCreationFailed", "planetExploded"];
    let callback_positions = callback_names.map(|name| {
        callbacks
            .find(&format!("data-callback-name=\"{name}\""))
            .unwrap()
    });
    assert!(callback_positions[0] < callback_positions[1]);
    assert!(callback_positions[1] < callback_positions[2]);
    assert!(callbacks.contains("{$request.body#/successCallbackUrl}"));
    assert!(callbacks.contains("{$request.body#/failureCallbackUrl}"));
    assert!(callbacks.contains("Information about which fields failed to validate"));
    assert!(callbacks.contains("Information about the newly exploded planet"));
    assert!(
        callbacks
            .contains("Your server should return this HTTP status code if no longer interested")
    );
    assert!(!callbacks.contains("auth-summary"));
    assert!(callbacks.contains("&quot;security&quot;: []"));
    assert!(callbacks.contains("data-code-label=\"JSON\""));
    assert!(callbacks.contains("callback-media-controls"));
    assert!(callbacks.contains("callback-section-heading\">Request Body</h3>"));
    assert!(callbacks.contains("callback-property-description-group"));
    assert!(callbacks.contains("callback-expression-variable"));
    assert!(!callbacks.contains("response-examples"));
    assert!(callbacks.contains("callback-source-pointer"));
    assert!(callbacks.contains("callback-section-heading\">Operation source</h3>"));
    assert!(callbacks.contains("<summary>View OpenAPI definition</summary>"));
    assert!(callbacks.contains("<figcaption>Operation JSON "));
    assert!(callbacks.contains("<summary>Containing path item</summary>"));
    assert!(!callbacks.contains("data-code-label=\"cURL\""));
    assert_eq!(callbacks.matches("data-callback-reader").count(), 3);
    assert_eq!(manifest["operation_routes"].as_object().unwrap().len(), 11);
    assert!(
        !manifest["operation_routes"]
            .to_string()
            .contains("planetCreated")
    );
    let habitability_pointer = b"#/components/schemas/Planet/properties/habitabilityIndex";
    let habitability_anchor = format!(
        "field-{}",
        habitability_pointer
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    );
    let planet_model = fs::read_to_string(
        root.served_dir
            .join("reference/models/scalar/Planet/index.html"),
    )
    .expect("rendered Planet model page");
    assert!(planet_model.contains(&format!("id=\"{habitability_anchor}\">habitabilityIndex")));
    assert!(!planet_model.contains(&format!("id=\"{habitability_anchor}\" tabindex=")));
    assert!(create_html.contains("data-code-label=\"cURL\""));
    assert!(create_html.contains("class=\"c-variable c-function c-shell\">curl"));
    assert!(create_html.contains("class=\"c-variable c-parameter c-option c-shell\""));
    assert!(create_html.contains("</span>request</span> POST"));
    assert!(create_html.contains("https://galaxy.scalar.com/planets"));
    assert!(create_html.contains("class=\"c-meta c-structure c-dictionary c-key c-json\""));
    assert!(create_html.contains("class=\"c-meta c-structure c-dictionary c-value c-json\""));
    assert!(create_html.contains("class=\"c-constant c-numeric c-json\""));
    assert!(create_html.contains("class=\"c-variable c-function c-shell\""));
    assert!(create_html.contains("class=\"c-punctuation c-definition c-parameter c-shell\""));

    let operation_index_route = manifest["content_source_files"]["/reference/operations/"]
        .as_str()
        .expect("operation index mapping");
    let operation_index = fs::read_to_string(root.source_dir.join(operation_index_route))
        .expect("generated operation index");
    assert!(
        operation_index.find("updatePlanet").unwrap()
            < operation_index.find("deletePlanet").unwrap()
    );
    assert!(
        operation_index.find("uploadImage").unwrap()
            < operation_index.find("webhook-newPlanet-post").unwrap()
    );

    let model_index_route = manifest["content_source_files"]["/reference/models/"]
        .as_str()
        .expect("model index mapping");
    let model_index =
        fs::read_to_string(root.source_dir.join(model_index_route)).expect("generated model index");
    assert!(model_index.find("User").unwrap() < model_index.find("Credentials").unwrap());

    let generic_route =
        manifest["content_source_files"]["/reference/models/scalar/PaginatedResource/"]
            .as_str()
            .expect("generic model content mapping");
    let generic_source = fs::read_to_string(root.source_dir.join(generic_route))
        .expect("generated generic schema content");
    assert!(generic_source.contains("JSON representation parsed from YAML"));
    assert!(!generic_source.contains("Original schema JSON"));
    assert!(generic_source.contains("Dynamic reference static fallback"));
    assert!(generic_source.contains("#/components/schemas/PaginatedResource/$defs/itemType"));

    let prefix_dir = temp.path().join("prefix-build");
    let mut prefix_options = BuildOptions::new(&config, &prefix_dir);
    prefix_options.base_path = "/planets-reference".to_owned();
    prefix_options.cobalt = native_program("COBALT", "cobalt");
    prefix_options.pagefind = native_program("PAGEFIND", "pagefind");
    let prefix = build(&prefix_options).expect("actual prefixed Cobalt and Pagefind Planets build");
    let prefixed_overview = fs::read_to_string(prefix.served_dir.join("reference/index.html"))
        .expect("prefixed Planets reference overview");
    assert!(prefixed_overview.contains("href=\"operations/\">operations</a>"));
    assert!(prefixed_overview.contains("href=\"models/\">models</a>"));
    let prefixed_get = prefix.served_dir.join("reference/getAllData/index.html");
    assert!(prefixed_get.is_file());
    let prefixed_html = fs::read_to_string(prefixed_get).expect("prefixed GET /planets HTML");
    assert!(prefixed_html.contains("/planets-reference/reference/models/scalar/Planet/"));
    let prefixed_get_token =
        fs::read_to_string(prefix.served_dir.join("reference/getToken/index.html"))
            .expect("prefixed getToken operation page");
    let prefixed_retry_after = response_panel(&prefixed_get_token, "429");
    assert!(prefixed_retry_after.contains("Retry-After"));
    assert!(prefixed_retry_after.contains("&quot;example&quot;: 60"));
    let prefixed_upload =
        fs::read_to_string(prefix.served_dir.join("reference/uploadImage/index.html"))
            .expect("prefixed uploadImage operation page");
    let prefixed_cache_control = response_panel(&prefixed_upload, "200");
    assert!(prefixed_cache_control.contains("#/components/headers/X-Cache-Control"));
    assert!(
        prefixed_cache_control.contains("&quot;example&quot;: &quot;max-age=3600, public&quot;")
    );
    let prefixed_webhook = fs::read_to_string(
        prefix
            .served_dir
            .join("reference/webhook-newPlanet-post/index.html"),
    )
    .expect("prefixed native newPlanet webhook page");
    assert!(prefixed_webhook.contains("<h1 class=\"operation-title\">New Planet</h1>"));
    let prefixed_sidebar: Value = serde_json::from_slice(
        &fs::read(
            prefix
                .source_dir
                .join("_data/akibiyori_reference_sidebar.json"),
        )
        .expect("prefixed sidebar data"),
    )
    .expect("prefixed sidebar JSON");
    assert_eq!(
        prefixed_sidebar["overview"]["href"],
        "/planets-reference/reference/"
    );
    assert_eq!(prefixed_sidebar["groups"], json!([]));
    assert_eq!(prefixed_sidebar["contracts"].as_array().unwrap().len(), 1);
    assert_eq!(
        prefixed_sidebar["contracts"][0]["groups"][0]["links"][0]["href"],
        "/planets-reference/reference/getAllData/"
    );
    let prefixed_planet_model = fs::read_to_string(
        prefix
            .served_dir
            .join("reference/models/scalar/Planet/index.html"),
    )
    .expect("prefixed Planet model page");
    assert!(
        prefixed_planet_model.contains(&format!("id=\"{habitability_anchor}\">habitabilityIndex"))
    );
    assert!(!prefixed_planet_model.contains(&format!("id=\"{habitability_anchor}\" tabindex=")));
    assert!(assert_model_field_links_resolve(&prefix.served_dir, "/planets-reference") >= 2);
    let prefixed_search = fs::read_to_string(prefix.served_dir.join("search/index.html"))
        .expect("prefixed search page");
    assert!(prefixed_search.contains("/planets-reference/pagefind/pagefind-ui.js"));
    assert!(prefixed_search.contains("/planets-reference/js/akibiyori-search.js"));
}

#[test]
fn callback_components_render_as_distinct_native_readers_without_new_routes() {
    fn assert_last_chain_order(html: &str, expected: &[&str]) {
        let chain_at = html
            .rfind("<dt>Reference chain</dt>")
            .expect("modern source chain owner");
        let chain_end = html[chain_at..]
            .find("</ul>")
            .map(|offset| chain_at + offset)
            .expect("closed source chain list");
        let chain = &html[chain_at..chain_end];
        let positions = expected
            .iter()
            .map(|pointer| chain.find(pointer).expect("source chain pointer"))
            .collect::<Vec<_>>();
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "chain order: {chain}"
        );
    }
    let temp = TempDir::new().expect("independently authored callback fixture");
    let config = temp.path().join("config.json");
    let spec_path = temp.path().join("callbacks.json");
    let page_path = temp.path().join("index.md");
    let reference_page_path = temp.path().join("reference.md");
    let callback_schema = json!({
        "$id":"https://example.invalid/callback-resource",
        "$defs":{"Inner":{"type":"object","description":"JSON callback schema summary","properties":{"binding":{"type":"string","const":"correct resource"}}}},
        "$ref":"#/$defs/Inner"
    });
    let callback_field_schema = json!({
        "type":"object",
        "properties":{"binding":{"type":"string","const":"separate field schema"}}
    });
    let spec = json!({
        "openapi":"3.1.0",
        "info":{"title":"Callback component controls","version":"1"},
        "security":[{"token":[]}],
        "paths":{
            "/parent":{
                "post":{
                    "operationId":"createParent",
                    "callbacks":{
                        "firstDelivery":{"$ref":"#/components/callbacks/Shared"},
                        "secondDelivery":{"$ref":"#/components/callbacks/Shared"},
                        "x-notice":{"$ref":"#/components/callbacks/Shared"}
                    },
                    "responses":{"201":{"description":"Created"}}
                }
            }
        },
        "components":{
            "securitySchemes":{"token":{"type":"http","scheme":"bearer"}},
            "callbacks":{
                "Shared":{
                    "{$request.body#/firstUrl}":{
                        "post":{
                            "security":[],
                            "parameters":[{"name":"trace","in":"header","schema":callback_field_schema.clone()}],
                            "requestBody":{"content":{
                                "application/json":{"schema":callback_schema.clone(),"examples":{"sample":{"value":{"binding":"first"}}}},
                                "application/xml":{"schema":{"$ref":"#/components/schemas/Thing"}}
                            }},
                            "responses":{"200":{"$ref":"#/components/responses/Ack"},"204":{"description":"No content"}}
                        }
                    },
                    "{$request.query#/secondUrl}":{
                        "put":{
                            "security":[],
                            "requestBody":{"content":{"application/json":{"schema":{"$ref":"#/components/schemas/Thing"}}}},
                            "responses":{"202":{"description":"Queued"}}
                        }
                    },
                    "{$request.query#/inlineUrl}":{
                        "patch":{
                            "security":[],
                            "responses":{"200":{
                                "description":"Inline acknowledgement",
                                "content":{"application/json":{
                                    "schema":callback_field_schema.clone(),
                                    "example":{"binding":"inline acknowledgement"}
                                }}
                            }}
                        }
                    },
                    "{$request.query#/unavailableUrl}":{
                        "delete":{
                            "security":[],
                            "responses":{"200":{"$ref":"#/components/responses/NoSample"}}
                        }
                    }
                }
            },
            "responses": {
                "Ack": {
                    "description": "Acknowledged",
                    "headers": {
                        "X<&-Trace": {
                            "description": "Literal header value <script>alert('header')</script>",
                            "schema": {
                                "type": "string",
                                "example": "</code><script>alert('example')</script>"
                            }
                        },
                        "X-Canonical": {
                            "$ref": "#/components/headers/AliasHeader"
                        }
                    },
                    "content": {
                        "application/json": {
                            "schema": callback_field_schema.clone(),
                            "examples": {
                                "confirmed": {
                                    "summary": "Confirmed acknowledgement",
                                    "value": {"binding": "acknowledged"}
                                }
                            }
                        }
                    }
                },
                "NoSample": {
                    "description": "Acknowledgement without a supplied XML sample",
                    "content": {
                        "application/xml": {"schema": {"type": "string"}}
                    }
                }
            },
            "headers": {
                "AliasHeader": {
                    "$ref": "#/components/headers/CanonicalHeader"
                },
                "CanonicalHeader": {
                    "description": "Resolved header description",
                    "schema": {
                        "type": "integer",
                        "example": 37
                    }
                }
            },
            "schemas":{"Thing":{"type":"object","description":"XML callback schema summary","properties":{"label":{"type":"string","examples":["value"]}}}}
        }
    });
    fs::write(
        &spec_path,
        serde_json::to_vec_pretty(&spec).expect("serialize callback fixture"),
    )
    .expect("write callback fixture");
    fs::write(
        &page_path,
        "# Callback fixture\n\nA small independently authored reader control.\n",
    )
    .expect("write authored page");
    fs::write(&reference_page_path, "# Callback Fixture API\n").expect("write reference overview");
    let config_value = json!({
        "version":1,
        "title":"Callback Reader Fixture",
        "contracts":[{"id":"callback-fixture","label":"Callback Fixture","path":"callbacks.json"}],
        "pages":[
            {"source":"index.md","title":"Callback fixture","route":"/"},
            {"source":"reference.md","title":"Callback Fixture API","route":"/reference/"}
        ],
        "reference":{"layout":"columns"}
    });
    fs::write(
        &config,
        serde_json::to_vec_pretty(&config_value).expect("serialize fixture config"),
    )
    .expect("write fixture config");

    let mut options = BuildOptions::new(&config, temp.path().join("native-build"));
    options.cobalt = native_program("COBALT", "cobalt");
    options.pagefind = native_program("PAGEFIND", "pagefind");
    let report = build(&options).expect("real Cobalt and Pagefind callback fixture build");
    assert_eq!(report.generation.operation_pages, 1);
    assert_eq!(report.generation.model_pages, 1);
    let manifest: Value = serde_json::from_slice(
        &fs::read(report.source_dir.join("_data/akibiyori-manifest.json"))
            .expect("callback route manifest"),
    )
    .expect("callback manifest JSON");
    assert_eq!(manifest["operation_routes"].as_object().unwrap().len(), 1);
    assert!(
        !manifest["operation_routes"]
            .to_string()
            .contains("Delivery")
    );
    let html = fs::read_to_string(report.served_dir.join("reference/createParent/index.html"))
        .expect("native parent operation");
    let start = html
        .find("callback-readers")
        .expect("callback reader group");
    let end = html
        .find("<section class=\"operation-section\"><h2>Operation source</h2>")
        .expect("parent operation source section after callback readers");
    let callbacks = &html[start..end];
    let expected_order = [
        ("firstDelivery", "{$request.body#/firstUrl}", "POST"),
        ("firstDelivery", "{$request.query#/secondUrl}", "PUT"),
        ("firstDelivery", "{$request.query#/inlineUrl}", "PATCH"),
        (
            "firstDelivery",
            "{$request.query#/unavailableUrl}",
            "DELETE",
        ),
        ("secondDelivery", "{$request.body#/firstUrl}", "POST"),
        ("secondDelivery", "{$request.query#/secondUrl}", "PUT"),
        ("secondDelivery", "{$request.query#/inlineUrl}", "PATCH"),
        (
            "secondDelivery",
            "{$request.query#/unavailableUrl}",
            "DELETE",
        ),
        ("x-notice", "{$request.body#/firstUrl}", "POST"),
        ("x-notice", "{$request.query#/secondUrl}", "PUT"),
        ("x-notice", "{$request.query#/inlineUrl}", "PATCH"),
        ("x-notice", "{$request.query#/unavailableUrl}", "DELETE"),
    ];
    let positions = expected_order.map(|(name, expression, method)| {
        let marker = format!("data-callback-name=\"{name}\" data-callback-expression=\"{expression}\" data-callback-method=\"{method}\"");
        callbacks.find(&marker).unwrap_or_else(|| panic!("native callback marker {marker:?}"))
    });
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(callbacks.contains("data-media-select disabled"));
    assert!(callbacks.contains("data-choice-select disabled"));
    assert!(callbacks.contains("data-example-select disabled"));
    assert!(callbacks.contains("aria-label=\"HTTP status\""));
    assert!(callbacks.contains("data-parameter-card data-parameter-name=\"trace\""));
    assert!(callbacks.contains("<summary>Parameter source</summary>"));
    assert!(callbacks.contains("<summary>Parameter definition</summary>"));
    assert!(callbacks.contains("class=\"callback-request-subheader\"><span>Request Body</span>"));
    assert!(callbacks.contains("data-callback-description-slot"));
    assert!(callbacks.contains("data-callback-media-label"));
    assert!(callbacks.contains("class=\"callback-fallback-media\">application/json</p>"));
    assert!(callbacks.contains("class=\"callback-fallback-media\">application/xml</p>"));
    assert!(
        callbacks
            .contains("data-callback-schema-description><p>JSON callback schema summary</p></div>")
    );
    assert!(
        callbacks
            .contains("data-callback-schema-description><p>XML callback schema summary</p></div>")
    );
    assert!(
        callbacks
            .find("class=\"callback-request-subheader\"")
            .unwrap()
            < callbacks
                .find("<section class=\"example-variant\" data-example-panel")
                .unwrap(),
        "request variant panels follow the shared request-body controls"
    );
    let first_request_group = callbacks
        .find("<section class=\"example-card example-group\">")
        .expect("callback request example group");
    let first_request_panel = callbacks[first_request_group..]
        .find("<section class=\"example-variant\" data-example-panel")
        .map(|offset| first_request_group + offset)
        .expect("direct request example panel");
    let request_header = &callbacks[first_request_group..first_request_panel];
    assert_eq!(
        request_header
            .matches("<header class=\"example-card-header\">")
            .count(),
        1
    );
    assert_eq!(
        request_header
            .matches("class=\"callback-request-subheader\"")
            .count(),
        1
    );
    assert_eq!(request_header.matches("data-example-copy type=").count(), 1);
    assert!(
        request_header.find("callback-request-subheader").unwrap()
            < request_header.find("data-example-copy type=").unwrap()
    );
    assert!(
        request_header.ends_with("</div>"),
        "example panels remain direct children of their group"
    );
    assert!(callbacks.contains("data-code-label=\"JSON\""));
    assert!(callbacks.contains("data-media-label=\"application/xml\""));
    assert!(!callbacks.contains("data-code-label=\"cURL\""));
    assert!(!callbacks.contains("auth-summary"));
    assert!(callbacks.contains("No content"));
    assert!(callbacks.contains("firstUrl"));
    assert!(callbacks.contains("secondUrl"));
    assert!(callbacks.contains("data-callback-name=\"x-notice\""));
    assert!(callbacks.contains("https://example.invalid/callback-resource"));
    assert!(callbacks.contains("correct resource"));
    assert!(callbacks.contains("#/components/callbacks/Shared/"));
    assert_eq!(
        callbacks
            .matches("class=\"example-card example-group response-examples\"")
            .count(),
        9,
        "only callback expressions with resolved response media get an example card"
    );
    assert_eq!(
        callbacks
            .matches("data-example-label=\"confirmed\"")
            .count(),
        3
    );
    let ack_status = response_panel(callbacks, "200");
    assert!(ack_status.contains("class=\"response-contract-source\""));
    assert!(ack_status.contains("<summary>Response definition</summary>"));
    assert!(ack_status.contains(">#/components/responses/Ack</code>"));
    assert!(callbacks.contains("&quot;$ref&quot;: &quot;#/components/responses/Ack&quot;"));
    assert!(ack_status.contains("#/components/headers/AliasHeader"));
    assert!(ack_status.contains("#/components/responses/Ack/headers/X&lt;&amp;-Trace"));
    assert!(ack_status.contains("Header <code>X&lt;&amp;-Trace</code>"));
    assert!(
        ack_status
            .contains("Literal header value &lt;script&gt;alert(&#39;header&#39;)&lt;/script&gt;")
    );
    assert!(
        ack_status.contains("&lt;/code&gt;&lt;script&gt;alert(&#39;example&#39;)&lt;/script&gt;")
    );
    assert!(ack_status.contains("#/components/responses/Ack/headers/X-Canonical"));
    assert!(ack_status.contains("&quot;$ref&quot;: &quot;#/components/headers/AliasHeader&quot;"));
    assert_last_chain_order(
        ack_status,
        &[
            "#/components/responses/Ack/headers/X-Canonical",
            "#/components/headers/AliasHeader",
            "#/components/headers/CanonicalHeader",
        ],
    );
    assert!(ack_status.contains("Resolved header description"));
    assert!(ack_status.contains("&quot;example&quot;: 37"));
    assert!(!ack_status.contains("<script>alert('header')"));
    assert!(!ack_status.contains("<script>alert('example')"));
    assert_eq!(
        callbacks.matches("data-example-label=\"Example\"").count(),
        3
    );
    let unavailable_response_tags = callbacks
        .split("<section class=\"example-variant\"")
        .skip(1)
        .filter_map(|variant| variant.split_once('>').map(|(tag, _)| tag))
        .filter(|tag| {
            tag.contains("data-example-label=\"XML example unavailable\"")
                && tag.contains("data-example-unavailable=\"true\"")
                && tag.contains("data-response-example")
        })
        .count();
    assert_eq!(unavailable_response_tags, 3);
    let ids = html
        .split(" id=\"")
        .skip(1)
        .map(|tail| tail.split('"').next().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        ids.iter().collect::<BTreeSet<_>>().len(),
        ids.len(),
        "reused callback components still receive unique DOM IDs"
    );
    let callback_binding_ids = |document: &str| {
        let mut by_name = BTreeMap::<String, BTreeSet<String>>::new();
        let mut offset = 0;
        while let Some(relative) = document[offset..].find("data-property-name=\"binding\"") {
            let property_at = offset + relative;
            let property_tag = document[..property_at]
                .rfind("<section class=\"property-card\"")
                .expect("binding field property row");
            let tag_end = document[property_at..]
                .find('>')
                .expect("property row tag end")
                + property_at;
            let tag = &document[property_tag..tag_end];
            let field_id = tag
                .split("id=\"")
                .nth(1)
                .and_then(|value| value.split('"').next())
                .expect("generated field ID");
            let name_start = document[..property_tag]
                .rfind("data-callback-name=\"")
                .expect("enclosing callback occurrence")
                + "data-callback-name=\"".len();
            let name = document[name_start..]
                .split('"')
                .next()
                .expect("callback name");
            by_name
                .entry(name.to_owned())
                .or_default()
                .insert(field_id.to_owned());
            offset = property_at + "data-property-name=\"binding\"".len();
        }
        by_name
    };
    let original_binding_ids = callback_binding_ids(&html);
    for name in ["firstDelivery", "secondDelivery", "x-notice"] {
        assert_eq!(
            original_binding_ids[name].len(),
            4,
            "parameter, request media, referenced response, and inline response field anchors belong to {name}"
        );
    }
    assert!(
        original_binding_ids["firstDelivery"].is_disjoint(&original_binding_ids["secondDelivery"])
    );
    assert!(original_binding_ids["firstDelivery"].is_disjoint(&original_binding_ids["x-notice"]));
    assert!(original_binding_ids["secondDelivery"].is_disjoint(&original_binding_ids["x-notice"]));

    let mut reversed_spec = spec.clone();
    let callbacks = reversed_spec["paths"]["/parent"]["post"]["callbacks"]
        .as_object_mut()
        .expect("callback map");
    let entries = std::mem::take(callbacks);
    for (name, callback) in entries.into_iter().rev() {
        callbacks.insert(name, callback);
    }
    fs::write(
        &spec_path,
        serde_json::to_vec_pretty(&reversed_spec).expect("serialize reordered callback map"),
    )
    .expect("write reordered callback map");
    let reversed_output = temp.path().join("reversed-callback-order");
    generate(&config, &reversed_output, "").expect("generate reordered callback map");
    let reversed_html = generated_source(&reversed_output, "/reference/createParent/");
    assert_eq!(
        callback_binding_ids(&reversed_html),
        original_binding_ids,
        "field identity stays attached to callback name when the callback map is reversed"
    );
    assert!(
        html.contains("data-callback-content"),
        "readers remain in static details markup without JavaScript"
    );

    let mut prefix_options = BuildOptions::new(&config, temp.path().join("prefix-native-build"));
    prefix_options.base_path = "/callback-prefix".to_owned();
    prefix_options.cobalt = native_program("COBALT", "cobalt");
    prefix_options.pagefind = native_program("PAGEFIND", "pagefind");
    let prefix_report = build(&prefix_options).expect("prefixed callback response build");
    let prefix_html = fs::read_to_string(
        prefix_report
            .served_dir
            .join("reference/createParent/index.html"),
    )
    .expect("prefixed callback operation");
    let prefix_callbacks_start = prefix_html
        .find("callback-readers")
        .expect("prefixed callback reader group");
    let prefix_callbacks_end = prefix_html
        .find("<section class=\"operation-section\"><h2>Operation source</h2>")
        .expect("prefixed parent operation source section");
    let prefix_callbacks = &prefix_html[prefix_callbacks_start..prefix_callbacks_end];
    let prefix_ack = response_panel(prefix_callbacks, "200");
    assert_last_chain_order(
        prefix_ack,
        &[
            "#/components/responses/Ack/headers/X-Canonical",
            "#/components/headers/AliasHeader",
            "#/components/headers/CanonicalHeader",
        ],
    );
    assert!(prefix_ack.contains("Header <code>X&lt;&amp;-Trace</code>"));
    assert!(
        prefix_ack.contains("&lt;/code&gt;&lt;script&gt;alert(&#39;example&#39;)&lt;/script&gt;")
    );
    assert_eq!(
        prefix_callbacks
            .matches("class=\"example-card example-group response-examples\"")
            .count(),
        9
    );
    assert_eq!(
        prefix_callbacks
            .matches("data-example-label=\"confirmed\"")
            .count(),
        3
    );
    assert_eq!(
        prefix_callbacks
            .matches("data-example-label=\"Example\"")
            .count(),
        3
    );
    let prefix_unavailable_responses = prefix_callbacks
        .split("<section class=\"example-variant\"")
        .skip(1)
        .filter_map(|variant| variant.split_once('>').map(|(tag, _)| tag))
        .filter(|tag| {
            tag.contains("data-example-label=\"XML example unavailable\"")
                && tag.contains("data-example-unavailable=\"true\"")
                && tag.contains("data-response-example")
        })
        .count();
    assert_eq!(prefix_unavailable_responses, 3);

    let mut source_config = config_value;
    source_config["reference"]["layout"] = json!("source");
    fs::write(
        &config,
        serde_json::to_vec(&source_config).expect("serialize source-layout config"),
    )
    .expect("write source-layout config");
    let source_output = temp.path().join("source-layout");
    let source_report = generate(&config, &source_output, "").expect("generate source layout");
    assert!(source_report.diagnostics.iter().any(|diagnostic| {
        diagnostic.pointer == "#/paths/~1parent/post/callbacks"
            && diagnostic
                .message
                .contains("not interpreted in the concise view")
    }));
    let source_operation = generated_source(&source_output, "/reference/createParent/");
    assert!(!source_operation.contains("data-callback-reader"));
}

#[test]
fn callback_map_name_with_extension_prefix_is_rendered_as_a_callback() {
    let temp = TempDir::new().expect("callback identifier fixture");
    let config = temp.path().join("config.json");
    let spec_path = temp.path().join("callbacks.json");
    fs::write(temp.path().join("index.md"), "# Reader\n").expect("write home page");
    fs::write(temp.path().join("reference.md"), "# API\n").expect("write reference page");
    let spec = json!({
        "openapi":"3.1.0",
        "info":{"title":"Callback identifier control","version":"1"},
        "paths":{
            "/parent":{
                "post":{
                    "operationId":"createParent",
                    "callbacks":{
                        "x-notice":{
                            "{$request.body#/callbackUrl}":{
                                "post":{
                                    "security":[],
                                    "requestBody":{"content":{"application/json":{
                                        "schema":{"type":"object","properties":{"received":{"type":"string"}}},
                                        "examples":{"delivered":{"value":{"received":"read-only"}}}
                                    }}},
                                    "responses":{"200":{"description":"Accepted"}}
                                }
                            }
                        }
                    }
                }
            }
        },
        "components":{"schemas":{}}
    });
    fs::write(
        &spec_path,
        serde_json::to_vec_pretty(&spec).expect("serialize extension-prefixed callback name"),
    )
    .expect("write callback contract");
    fs::write(
        &config,
        serde_json::to_vec_pretty(&json!({
            "version":1,
            "title":"Callback Identifier Control",
            "contracts":[{"id":"callback-name","label":"Callback Name","path":"callbacks.json"}],
            "pages":[
                {"source":"index.md","title":"Reader","route":"/"},
                {"source":"reference.md","title":"API","route":"/reference/"}
            ],
            "reference":{"layout":"columns"}
        }))
        .expect("serialize callback config"),
    )
    .expect("write callback config");

    let mut options = BuildOptions::new(&config, temp.path().join("native-build"));
    options.cobalt = native_program("COBALT", "cobalt");
    options.pagefind = native_program("PAGEFIND", "pagefind");
    let report = build(&options).expect("real native callback identifier build");
    assert_eq!(report.generation.operation_pages, 1);
    let html = fs::read_to_string(report.served_dir.join("reference/createParent/index.html"))
        .expect("native parent operation page");
    assert_eq!(html.matches("data-callback-reader").count(), 1);
    assert!(html.contains("data-callback-name=\"x-notice\""));
    assert!(html.contains("{$request.body#/callbackUrl}"));
    assert!(html.contains("read-only"));
}

#[test]
fn callback_reference_and_shape_failures_are_contextual_and_write_nothing() {
    let temp = TempDir::new().expect("callback failure controls");
    let config = temp.path().join("config.json");
    let spec_path = temp.path().join("callbacks.json");
    fs::write(temp.path().join("index.md"), "# Reader\n").expect("write home page");
    fs::write(temp.path().join("reference.md"), "# API\n").expect("write reference page");
    fs::write(
        &config,
        serde_json::to_vec(&json!({
            "version":1,
            "title":"Callback Failure Controls",
            "contracts":[{"id":"callback-failure","label":"Callback Failure","path":"callbacks.json"}],
            "pages":[
                {"source":"index.md","title":"Reader","route":"/"},
                {"source":"reference.md","title":"API","route":"/reference/"}
            ],
            "reference":{"layout":"columns"}
        }))
        .expect("serialize callback failure config"),
    )
    .expect("write callback failure config");
    let base_spec = json!({
        "openapi":"3.1.0",
        "info":{"title":"Callback failure controls","version":"1"},
        "paths":{"/parent":{"post":{
            "operationId":"createParent",
            "callbacks":{"delivery":{"$ref":"#/components/callbacks/Callback"}},
            "responses":{"201":{"description":"Created"}}
        }}},
        "components":{
            "callbacks":{"Callback":{"{$request.body#/callbackUrl}":{
                "post":{"security":[],"responses":{"200":{"description":"Accepted","headers":{"X-Declared":{"description":"Header value","schema":{"type":"string","example":"ok"}}}}}}
            }}},
            "headers":{"Present":{"description":"Present header","schema":{"type":"string"}}},
            "schemas":{"Thing":{"type":"object"}}
        }
    });
    let assert_failure = |case: &str, spec: Value, expected: &str| {
        fs::write(
            &spec_path,
            serde_json::to_vec(&spec).expect("serialize failing callback spec"),
        )
        .expect("write failing callback spec");
        let output = temp.path().join(format!("out-{case}"));
        let error =
            generate(&config, &output, "").expect_err("invalid callback must fail generation");
        assert!(
            error.to_string().contains(expected),
            "{case} returned {error}"
        );
        assert!(
            !output.exists(),
            "{case} must fail before generated output is written"
        );
    };

    let mut missing = base_spec.clone();
    missing["paths"]["/parent"]["post"]["callbacks"]["delivery"] =
        json!({"$ref":"#/components/callbacks/Missing"});
    assert_failure("missing", missing, "has no target");

    let mut wrong_category = base_spec.clone();
    wrong_category["paths"]["/parent"]["post"]["callbacks"]["delivery"] =
        json!({"$ref":"#/components/schemas/Thing"});
    assert_failure(
        "wrong-category",
        wrong_category,
        "targets an unsupported object",
    );

    let mut cyclic = base_spec.clone();
    cyclic["components"]["callbacks"]["First"] = json!({"$ref":"#/components/callbacks/Second"});
    cyclic["components"]["callbacks"]["Second"] = json!({"$ref":"#/components/callbacks/First"});
    cyclic["paths"]["/parent"]["post"]["callbacks"]["delivery"] =
        json!({"$ref":"#/components/callbacks/First"});
    assert_failure("cyclic", cyclic, "cyclic callbacks reference chain");

    let mut missing_header = base_spec.clone();
    missing_header["components"]["callbacks"]["Callback"]["{$request.body#/callbackUrl}"]["post"]
        ["responses"]["200"]["headers"]["X-Declared"] =
        json!({"$ref":"#/components/headers/Missing"});
    assert_failure("missing-header", missing_header, "has no target");

    let mut wrong_category_header = base_spec.clone();
    wrong_category_header["components"]["callbacks"]["Callback"]["{$request.body#/callbackUrl}"]
        ["post"]["responses"]["200"]["headers"]["X-Declared"] =
        json!({"$ref":"#/components/schemas/Thing"});
    assert_failure(
        "wrong-category-header",
        wrong_category_header,
        "targets an unsupported object",
    );

    let mut cyclic_header = base_spec.clone();
    cyclic_header["components"]["headers"]["First"] = json!({"$ref":"#/components/headers/Second"});
    cyclic_header["components"]["headers"]["Second"] = json!({"$ref":"#/components/headers/First"});
    cyclic_header["components"]["callbacks"]["Callback"]["{$request.body#/callbackUrl}"]["post"]
        ["responses"]["200"]["headers"]["X-Declared"] =
        json!({"$ref":"#/components/headers/First"});
    assert_failure(
        "cyclic-header",
        cyclic_header,
        "cyclic headers reference chain",
    );

    let mut malformed_path_item = base_spec.clone();
    malformed_path_item["components"]["callbacks"]["Callback"] =
        json!({"{$request.body#/callbackUrl}":42});
    assert_failure("malformed-path-item", malformed_path_item, "path item at");

    let mut unsupported_path_item_ref = base_spec.clone();
    unsupported_path_item_ref["components"]["callbacks"]["Callback"] =
        json!({"{$request.body#/callbackUrl}":{"$ref":"#/paths/~1parent"}});
    assert_failure(
        "unsupported-path-item-ref",
        unsupported_path_item_ref,
        "path-item $ref is unsupported",
    );
}

#[test]
fn real_native_model_reference_links_use_emitted_ids_and_root_fallbacks() {
    let temp = TempDir::new().expect("synthetic native link root");
    let spec = json!({
        "openapi":"3.1.0",
        "info":{"title":"Canonical link controls","version":"1"},
        "paths":{
            "/references":{
                "get":{
                    "operationId":"readReferences",
                    "responses":{"200":{"description":"ok","content":{"application/json":{"schema":{"$ref":"#/components/schemas/Z_References"}}}}}
                }
            }
        },
        "components":{"schemas":{
            "A_DisplayTarget":{
                "type":"object",
                "properties":{
                    "display name":{"type":"string"},
                    "list":{"type":"array","items":{"type":"object","properties":{"value":{"type":"string"}}}}
                },
                "$defs":{"N":{"type":"object","properties":{"value":{"type":"string"}}}}
            },
            "Z_References":{
                "type":"object",
                "properties":{
                    "encoded":{"$ref":"#/components/schemas/A_DisplayTarget/properties/display%20name"},
                    "item schema":{"$ref":"#/components/schemas/A_DisplayTarget/properties/list/items"},
                    "definition property":{"$ref":"#/components/schemas/A_DisplayTarget/$defs/N/properties/value"}
                }
            }
        }}
    });
    let config = synthetic_config(
        &temp.path().join("input"),
        &spec,
        "# Canonical links\n",
        "/reference/",
    );

    let mut root_options = BuildOptions::new(&config, temp.path().join("root-build"));
    root_options.cobalt = native_program("COBALT", "cobalt");
    root_options.pagefind = native_program("PAGEFIND", "pagefind");
    let root = build(&root_options).expect("real root Cobalt and Pagefind build");
    let target = fs::read_to_string(
        root.served_dir
            .join("reference/models/test/A_DisplayTarget/index.html"),
    )
    .expect("rendered target model page");
    let references =
        fs::read_to_string(root.served_dir.join("reference/readReferences/index.html"))
            .expect("rendered operation using the referring model");
    let display_name_id = heading_id(&target, "display name");
    assert!(references.contains(&format!(
        "Schema reference: <code>#/components/schemas/A_DisplayTarget/properties/display%20name</code> → <a href=\"/reference/models/test/A_DisplayTarget/#{display_name_id}\">A_DisplayTarget</a> <code>#/components/schemas/A_DisplayTarget/properties/display name</code>"
    )));
    for canonical_pointer in [
        "#/components/schemas/A_DisplayTarget/properties/list/items",
        "#/components/schemas/A_DisplayTarget/$defs/N/properties/value",
    ] {
        assert!(references.contains(&format!(
            "Schema reference: <code>{canonical_pointer}</code> → <a href=\"/reference/models/test/A_DisplayTarget/\">A_DisplayTarget</a> <code>{canonical_pointer}</code>"
        )));
    }
    assert!(assert_model_field_links_resolve(&root.served_dir, "") >= 1);

    let mut prefix_options = BuildOptions::new(&config, temp.path().join("prefix-build"));
    prefix_options.base_path = "/canonical-links".to_owned();
    prefix_options.cobalt = native_program("COBALT", "cobalt");
    prefix_options.pagefind = native_program("PAGEFIND", "pagefind");
    let prefix = build(&prefix_options).expect("real prefixed Cobalt and Pagefind build");
    let prefix_target = fs::read_to_string(
        prefix
            .served_dir
            .join("reference/models/test/A_DisplayTarget/index.html"),
    )
    .expect("rendered prefixed target model page");
    let prefix_references = fs::read_to_string(
        prefix
            .served_dir
            .join("reference/readReferences/index.html"),
    )
    .expect("rendered prefixed operation using the referring model");
    let prefix_display_name_id = heading_id(&prefix_target, "display name");
    assert!(prefix_references.contains(&format!(
        "Schema reference: <code>#/components/schemas/A_DisplayTarget/properties/display%20name</code> → <a href=\"/canonical-links/reference/models/test/A_DisplayTarget/#{prefix_display_name_id}\">A_DisplayTarget</a> <code>#/components/schemas/A_DisplayTarget/properties/display name</code>"
    )));
    assert!(!prefix_references.contains("/canonical-links/canonical-links/"));
    for canonical_pointer in [
        "#/components/schemas/A_DisplayTarget/properties/list/items",
        "#/components/schemas/A_DisplayTarget/$defs/N/properties/value",
    ] {
        assert!(prefix_references.contains(&format!(
            "Schema reference: <code>{canonical_pointer}</code> → <a href=\"/canonical-links/reference/models/test/A_DisplayTarget/\">A_DisplayTarget</a> <code>{canonical_pointer}</code>"
        )));
    }
    assert!(assert_model_field_links_resolve(&prefix.served_dir, "/canonical-links") >= 1);
}

#[test]
fn real_cobalt_build_maps_dotted_logical_routes_to_directory_indexes() {
    let temp = TempDir::new().expect("dotted route root");
    let spec = json!({
        "openapi":"3.0.0",
        "info":{"title":"Dotted route control","version":"1"},
        "paths":{
            "/thing":{
                "get":{
                    "operationId":"get.v1",
                    "responses":{"200":{"description":"ok"}}
                }
            }
        },
        "components":{"schemas":{"Thing.v1":{"type":"object"}}}
    });
    let config = synthetic_config(
        &temp.path().join("input"),
        &spec,
        "# Dotted guide\n",
        "/reference/",
    );
    let mut config_value: Value =
        serde_json::from_slice(&fs::read(&config).expect("read config")).expect("config JSON");
    config_value["pages"]
        .as_array_mut()
        .expect("pages")
        .push(json!({
            "source":"page.md",
            "title":"Dotted guide",
            "route":"/guide.v1/"
        }));
    fs::write(
        &config,
        serde_json::to_vec_pretty(&config_value).expect("serialize config"),
    )
    .expect("write dotted route config");

    let mut options = BuildOptions::new(&config, temp.path().join("build"));
    options.cobalt = native_program("COBALT", "cobalt");
    options.pagefind = native_program("PAGEFIND", "pagefind");
    let report = build(&options).expect("actual Cobalt/Pagefind dotted route build");
    let manifest: Value = serde_json::from_slice(
        &fs::read(report.source_dir.join("_data/akibiyori-manifest.json"))
            .expect("dotted route manifest"),
    )
    .expect("dotted route manifest JSON");
    assert!(
        manifest["authored_routes"]
            .as_array()
            .expect("authored routes")
            .contains(&json!("/guide.v1/"))
    );
    assert_eq!(manifest["operation_routes"]["get.v1"], "/reference/get.v1/");
    assert_eq!(
        manifest["model_routes"]["test:Thing.v1"],
        "/reference/models/test/Thing.v1/"
    );
    for relative in [
        "guide.v1/index.html",
        "reference/get.v1/index.html",
        "reference/models/test/Thing.v1/index.html",
    ] {
        assert!(
            report.served_dir.join(relative).is_file(),
            "missing native target {relative}"
        );
    }
    assert!(report.served_dir.join("guide.v1").is_dir());
    assert!(report.served_dir.join("guide.v1/index.html").is_file());
}

#[test]
fn native_build_preflights_tools_and_output_without_writing() {
    let temp = TempDir::new().expect("build temp root");
    let config = example_root().join("config.json");
    let output = temp.path().join("missing-pagefind");
    let mut options = BuildOptions::new(&config, &output);
    options.cobalt = native_program("COBALT", "cobalt");
    options.pagefind = temp.path().join("not-an-installed-pagefind");
    assert!(matches!(
        build(&options),
        Err(akibiyori::Error::NativeSpawn {
            stage: "Pagefind version",
            ..
        })
    ));
    assert!(
        !output.exists(),
        "tool preflight failure must leave output absent"
    );

    let mismatch_output = temp.path().join("version-mismatch");
    let mut mismatch = BuildOptions::new(&config, &mismatch_output);
    mismatch.cobalt = native_program("COBALT", "cobalt");
    mismatch.pagefind = mismatch.cobalt.clone();
    assert!(matches!(
        build(&mismatch),
        Err(akibiyori::Error::NativeVersion { .. })
    ));
    assert!(
        !mismatch_output.exists(),
        "version mismatch must leave output absent"
    );

    let nonempty = temp.path().join("nonempty");
    fs::create_dir(&nonempty).expect("create nonempty output");
    fs::write(nonempty.join("keep.txt"), "preserve").expect("write output sentinel");
    let mut nonempty_options = BuildOptions::new(&config, &nonempty);
    nonempty_options.cobalt = native_program("COBALT", "cobalt");
    nonempty_options.pagefind = native_program("PAGEFIND", "pagefind");
    assert!(matches!(
        build(&nonempty_options),
        Err(akibiyori::Error::Invalid(_))
    ));
    assert_eq!(
        fs::read_to_string(nonempty.join("keep.txt")).expect("preserved output sentinel"),
        "preserve"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let real_dir = temp.path().join("real-output");
        fs::create_dir(&real_dir).expect("create real output target");
        let link = temp.path().join("linked-output");
        symlink(&real_dir, &link).expect("create output symlink");
        let mut linked_options = BuildOptions::new(&config, &link);
        linked_options.cobalt = native_program("COBALT", "cobalt");
        linked_options.pagefind = native_program("PAGEFIND", "pagefind");
        assert!(matches!(
            build(&linked_options),
            Err(akibiyori::Error::Invalid(_))
        ));
        assert!(
            fs::read_dir(&real_dir)
                .expect("real output remains empty")
                .next()
                .is_none()
        );
    }
}

#[test]
fn search_route_is_reserved_before_output_writes() {
    let temp = TempDir::new().expect("search collision root");
    let spec = json!({
        "openapi":"3.0.0",
        "info":{"title":"Search collision","version":"1"},
        "paths":{},
        "components":{"schemas":{}}
    });
    let config = synthetic_config(
        &temp.path().join("input"),
        &spec,
        "# Search collision\n",
        "/reference/",
    );
    let mut config_value: Value =
        serde_json::from_slice(&fs::read(&config).expect("read config")).expect("config JSON");
    config_value["pages"]
        .as_array_mut()
        .expect("pages")
        .push(json!({
            "source":"page.md",
            "title":"Search collision",
            "route":"/search/"
        }));
    fs::write(
        &config,
        serde_json::to_vec_pretty(&config_value).expect("serialize config"),
    )
    .expect("write search collision config");
    let output = temp.path().join("source");
    let error = generate(&config, &output, "").expect_err("reserved search route");
    assert!(error.to_string().contains("search route /search/ collides"));
    assert!(
        !output.exists(),
        "reserved-route failure must precede writes"
    );
}

#[test]
fn authored_routes_cannot_shadow_native_search_assets() {
    let temp = TempDir::new().expect("native asset collision root");
    let spec = json!({
        "openapi":"3.0.0",
        "info":{"title":"Asset collision","version":"1"},
        "paths":{},
        "components":{"schemas":{}}
    });
    for route in [
        "/pagefind/",
        "/pagefind/pagefind.js/",
        "/js/akibiyori-search.js/",
        "/css/akibiyori-tokens.css/",
        "/CSS/AKIBIYORI-TOKENS.CSS/",
        "/css/akibiyori-tokens.css/child/",
    ] {
        let input = temp.path().join(route.trim_matches('/').replace('/', "-"));
        let config = synthetic_config(&input, &spec, "# Asset collision\n", "/reference/");
        let mut config_value: Value =
            serde_json::from_slice(&fs::read(&config).expect("read config")).expect("config JSON");
        config_value["pages"]
            .as_array_mut()
            .expect("pages")
            .push(json!({
                "source":"page.md",
                "title":"Asset collision",
                "route":route
            }));
        fs::write(
            &config,
            serde_json::to_vec_pretty(&config_value).expect("serialize config"),
        )
        .expect("write asset collision config");
        let output = temp.path().join(format!("out-{}", route.len()));
        let error = generate(&config, &output, "").expect_err("reserved native asset path");
        assert!(
            error
                .to_string()
                .contains("public file/directory collision")
        );
        assert!(
            !output.exists(),
            "asset collision must precede output writes"
        );
    }
}

#[test]
fn generated_notices_match_all_retained_source_bytes_and_allow_generic_licenses_route() {
    let temp = TempDir::new().expect("built-in notice fixture");
    let spec = json!({
        "openapi":"3.0.0",
        "info":{"title":"Notice fixture","version":"1"},
        "paths":{},
        "components":{"schemas":{}}
    });
    let input = temp.path().join("input");
    let config = synthetic_config(&input, &spec, "# Reference\n", "/reference/");
    fs::write(
        input.join("licenses.md"),
        "# Site licenses\n\nAuthor-owned notices.\n",
    )
    .expect("write generic license page");
    let mut config_data: Value =
        serde_json::from_slice(&fs::read(&config).expect("read fixture config"))
            .expect("parse fixture config");
    config_data["pages"]
        .as_array_mut()
        .expect("pages")
        .push(json!({
            "source":"licenses.md",
            "title":"Site licenses",
            "route":"/licenses/"
        }));
    fs::write(
        &config,
        serde_json::to_vec_pretty(&config_data).expect("serialize fixture config"),
    )
    .expect("write config with generic licenses route");

    let output = temp.path().join("generated");
    generate(&config, &output, "").expect("generic /licenses/ route remains available");
    let generated: Value = serde_json::from_slice(
        &fs::read(output.join("_data/akibiyori-manifest.json")).expect("read route manifest"),
    )
    .expect("parse route manifest");
    let generic_page = generated["content_source_files"]["/licenses/"]
        .as_str()
        .expect("generic licenses route remains authored");
    assert!(output.join(generic_page).is_file());

    let notice_pairs: &[(&str, &[u8])] = &[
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
    assert_eq!(notice_pairs.len(), 28);
    for (relative, expected_bytes) in notice_pairs {
        assert_eq!(
            fs::read(output.join("licenses/akibiyori").join(relative))
                .unwrap_or_else(|error| panic!("read generated notice {relative}: {error}")),
            *expected_bytes,
            "generated notice bytes match tracked source: {relative}"
        );
    }
}

#[test]
fn generated_notice_namespace_rejects_authored_descendants_before_writes() {
    let spec = json!({
        "openapi":"3.0.0",
        "info":{"title":"Notice collision fixture","version":"1"},
        "paths":{},
        "components":{"schemas":{}}
    });
    for (index, route) in ["/licenses/akibiyori/", "/licenses/Akibiyori/extra/"]
        .into_iter()
        .enumerate()
    {
        let temp = TempDir::new().expect("notice collision fixture");
        let input = temp.path().join("input");
        let config = synthetic_config(&input, &spec, "# Reference\n", "/reference/");
        fs::write(input.join("collision.md"), "# Collision\n").expect("write authored page");
        let mut config_data: Value =
            serde_json::from_slice(&fs::read(&config).expect("read fixture config"))
                .expect("parse fixture config");
        config_data["pages"]
            .as_array_mut()
            .expect("pages")
            .push(json!({
                "source":"collision.md",
                "title":"Collision",
                "route":route
            }));
        fs::write(
            &config,
            serde_json::to_vec_pretty(&config_data).expect("serialize collision config"),
        )
        .expect("write collision config");

        let output = temp.path().join(format!("collision-{index}"));
        let error = generate(&config, &output, "").expect_err("reserved notice subtree");
        let message = error.to_string();
        assert!(
            message.contains("public file/directory collision"),
            "{message}"
        );
        assert!(
            message.contains("built-in licence notice bundle"),
            "{message}"
        );
        assert!(!output.exists(), "notice namespace error precedes writes");
    }
}

fn synthetic_config(dir: &Path, spec: &Value, page: &str, route: &str) -> PathBuf {
    fs::create_dir_all(dir).expect("create synthetic input directory");
    fs::write(
        dir.join("spec.json"),
        serde_json::to_vec_pretty(spec).expect("serialize spec"),
    )
    .expect("write spec");
    fs::write(dir.join("page.md"), page).expect("write page");
    let config = json!({
        "version": 1,
        "title": "Synthetic contract reader",
        "contracts": [{"id":"test","label":"Test contract","path":"spec.json"}],
        "pages": [{"source":"page.md","title":"Reference","route":route}],
        "navigation": []
    });
    fs::write(
        dir.join("config.json"),
        serde_json::to_vec_pretty(&config).expect("serialize config"),
    )
    .expect("write config");
    dir.join("config.json")
}

fn synthetic_yaml_config(dir: &Path, spec: &str, page: &str, route: &str) -> PathBuf {
    fs::create_dir_all(dir).expect("create synthetic YAML input directory");
    fs::write(dir.join("spec.yaml"), spec).expect("write YAML contract");
    fs::write(dir.join("page.md"), page).expect("write authored page");
    let config = json!({
        "version": 1,
        "title": "Synthetic YAML contract reader",
        "contracts": [{"id":"test","label":"Test contract","path":"spec.yaml"}],
        "pages": [{"source":"page.md","title":"Reference","route":route}],
        "navigation": []
    });
    fs::write(
        dir.join("config.json"),
        serde_json::to_vec_pretty(&config).expect("serialize YAML input config"),
    )
    .expect("write YAML input config");
    dir.join("config.json")
}

#[test]
fn malformed_and_trailing_json_keep_the_exported_typed_error() {
    let valid_spec = json!({
        "openapi":"3.0.0","paths":{},"components":{"schemas":{"Thing":{}}}
    });
    for source in ["{\n  \"openapi\":", "{\"openapi\":\"3.0.0\"} trailing"] {
        let temp = TempDir::new().expect("malformed JSON root");
        let input = temp.path().join("input");
        let config = synthetic_config(&input, &valid_spec, "# Reference\n", "/reference/");
        let contract_path = input.join("spec.json");
        fs::write(&contract_path, source).expect("write malformed contract JSON");
        let output = temp.path().join("output");
        let error = generate(&config, &output, "").expect_err("invalid JSON fails preflight");
        let Error::Json {
            path,
            source: json_error,
        } = &error
        else {
            panic!("expected typed JSON error, got {error:?}");
        };
        assert_eq!(path, &contract_path);
        assert!(json_error.line() >= 1);
        assert!(json_error.column() >= 1);
        assert!(std::error::Error::source(&error).is_some());
        assert!(!output.exists(), "JSON error must leave output absent");
    }
}

#[test]
fn nested_json_decode_error_keeps_the_actual_serde_source() {
    let multiline_value = r#"{
  "openapi": "3.0.3",
  "paths": {},
  "components": {
    "schemas": {
      "Thing": {
        "properties": {
          "value": {
            "type": "string",
            "description": "\uD800"
          }
        }
      }
    }
  }
}"#;
    let root_key = r#"{"openapi":"3.0.3","paths":{},"components":{"schemas":{}},"\uD800":true}"#;
    let nested_key = r#"{"openapi":"3.0.3","paths":{},"components":{"schemas":{"Thing":{"properties":{"\uD800":{"type":"string"}}}}}}"#;
    let cases = [
        (
            multiline_value,
            serde_json::from_str::<String>(r#""\uD800""#)
                .expect_err("the real scalar decoder rejects a lone surrogate"),
            true,
        ),
        (
            root_key,
            serde_json::from_str::<Value>(root_key)
                .expect_err("the real document decoder rejects a lone surrogate key"),
            false,
        ),
        (
            nested_key,
            serde_json::from_str::<Value>(r#"{"\uD800":{"type":"string"}}"#)
                .expect_err("the real nested-object decoder rejects a lone surrogate key"),
            false,
        ),
    ];

    for (contract, expected_source, value_relative) in cases {
        let temp = TempDir::new().expect("late JSON decode error root");
        let input = temp.path().join("input");
        let valid_spec = json!({
            "openapi":"3.0.0","paths":{},"components":{"schemas":{"Thing":{}}}
        });
        let config = synthetic_config(&input, &valid_spec, "# Reference\n", "/reference/");
        let contract_path = input.join("spec.json");
        fs::write(&contract_path, contract).expect("write escaped surrogate contract");

        let output = temp.path().join("output");
        let error = generate(&config, &output, "")
            .expect_err("invalid decoded Unicode scalar fails preflight");
        let Error::Json {
            path,
            source: json_error,
        } = &error
        else {
            panic!("expected typed JSON error, got {error:?}");
        };
        assert_eq!(path, &contract_path);
        assert_eq!(json_error.classify(), expected_source.classify());
        assert_eq!(json_error.line(), expected_source.line());
        assert_eq!(json_error.column(), expected_source.column());
        if value_relative {
            assert_eq!(
                json_error.line(),
                1,
                "position is relative to the raw value"
            );
        }
        let source = std::error::Error::source(&error).expect("preserve serde error as source");
        assert!(source.downcast_ref::<serde_json::Error>().is_some());
        assert!(!output.exists(), "JSON error must leave output absent");
    }
}

#[test]
fn dynamic_scope_follows_reference_traversal_not_lexical_ancestors_and_includes_current_resource() {
    let lexical_leak = json!({
        "openapi":"3.1.1","paths":{},
        "components":{"schemas":{
            "Use":{"$id":"https://example.test/Use","$ref":"https://example.test/B"},
            "ContainerA":{"$id":"https://example.test/A","$defs":{
                "outerT":{"$dynamicAnchor":"T","type":"string"},
                "B":{"$id":"https://example.test/B","$defs":{"fallback":{"$dynamicAnchor":"T","type":"number"}},"properties":{"value":{"$dynamicRef":"#T"}}}
            }}
        }}
    });
    let temp = TempDir::new().expect("lexical scope control root");
    let config = synthetic_config(
        &temp.path().join("input"),
        &lexical_leak,
        "# Reference\n",
        "/reference/",
    );
    let output = temp.path().join("lexical-source");
    generate(&config, &output, "").expect("reference traversal without ContainerA");
    let use_page = generated_source(&output, "/reference/models/test/Use/");
    let expected_static = "Dynamic reference static fallback: <code>#T</code> → <a href=\"/reference/models/test/ContainerA/\">ContainerA</a> <code>#/components/schemas/ContainerA/$defs/B/$defs/fallback</code>";
    assert!(
        use_page.contains(expected_static),
        "actual Use binding was not the B fallback: {use_page}"
    );
    assert!(!use_page.contains("Dynamic binding: <code>#T</code> → <a href=\"/reference/models/test/ContainerA/\">ContainerA</a> <code>#/components/schemas/ContainerA/$defs/outerT</code>"));

    let current_resource = json!({
        "openapi":"3.1.1","paths":{},
        "components":{"schemas":{
            "A":{"$id":"https://example.test/A","$defs":{"own":{"$dynamicAnchor":"T","type":"string"}},"properties":{"value":{"$dynamicRef":"https://example.test/B#T"}}},
            "B":{"$id":"https://example.test/B","$defs":{"fallback":{"$dynamicAnchor":"T","type":"number"}}}
        }}
    });
    let current_config = synthetic_config(
        &temp.path().join("current-input"),
        &current_resource,
        "# Reference\n",
        "/reference/",
    );
    let current_output = temp.path().join("current-source");
    generate(&current_config, &current_output, "").expect("current-resource dynamic binding");
    let a_page = generated_source(&current_output, "/reference/models/test/A/");
    let expected_current = "Dynamic binding: <code>https://example.test/B#T</code> → <a href=\"/reference/models/test/A/\">A</a> <code>#/components/schemas/A/$defs/own</code> (outer dynamic anchor)";
    assert!(
        a_page.contains(expected_current),
        "current A resource did not bind before B fallback: {a_page}"
    );
}

#[test]
fn openapi_30_ref_ignores_nested_sibling_schemas_but_31_checks_them() {
    for (version, should_fail) in [("3.0.3", false), ("3.1.1", true)] {
        let spec = json!({
            "openapi":version,"paths":{},
            "components":{"schemas":{
                "A":{"$ref":"#/components/schemas/B","properties":{"ignored":{"$ref":"#/components/schemas/Missing"}}},
                "B":{"type":"string"}
            }}
        });
        let temp = TempDir::new().expect("legacy sibling root");
        let config = synthetic_config(
            &temp.path().join("input"),
            &spec,
            "# Reference\n",
            "/reference/",
        );
        let output = temp.path().join("source");
        let result = generate(&config, &output, "");
        if should_fail {
            let error =
                result.expect_err("3.1 schema siblings participate in reference validation");
            assert!(error.to_string().contains("Missing"));
            assert!(
                !output.exists(),
                "3.1 missing sibling target fails before writes"
            );
        } else {
            result.expect("3.0 ignores siblings when the schema itself is a Reference Object");
            let source = generated_source(&output, "/reference/models/test/A/");
            assert!(source.contains("Schema reference"));
            assert!(
                source.contains("Missing"),
                "ignored sibling remains in escaped source JSON"
            );
            assert!(source.contains("Original schema JSON"));
        }
    }
}

#[test]
fn signed_yaml_radix_values_remain_strings_and_unsigned_forms_fail_before_output() {
    let temp = TempDir::new().expect("YAML radix cases");
    let accepted = "openapi: 3.1.1\npaths: {}\ncomponents:\n  schemas:\n    Thing:\n      description: -0xFF\n      example: +0o77\n";
    let config = synthetic_yaml_config(
        &temp.path().join("accepted"),
        accepted,
        "# Reference\n",
        "/reference/",
    );
    let output = temp.path().join("accepted-source");
    generate(&config, &output, "").expect("signed radix values are plain strings");
    let model = generated_source(&output, "/reference/models/test/Thing/");
    assert!(model.contains("-0xFF"));
    assert!(model.contains("+0o77"));

    for number in ["0xFF", "0o77"] {
        let spec = format!(
            "openapi: 3.1.1\npaths: {{}}\ncomponents:\n  schemas:\n    Thing:\n      description: {number}\n"
        );
        let config = synthetic_yaml_config(
            &temp.path().join(format!("unsupported-{number}")),
            &spec,
            "# Reference\n",
            "/reference/",
        );
        let output = temp.path().join(format!("unsupported-{number}-source"));
        let error = generate(&config, &output, "").expect_err("unsigned radix number unsupported");
        assert!(
            error
                .to_string()
                .contains("unsupported or invalid plain YAML number")
        );
        assert!(
            !output.exists(),
            "unsupported number must fail before writes"
        );
    }
}

#[test]
fn observatory_example_has_expected_routes_and_deterministic_source() {
    let first = TempDir::new().expect("first output");
    let second = TempDir::new().expect("second output");
    let out_a = first.path().join("source-a");
    let out_b = second.path().join("source-b");
    let report_a = generate_example("config.json", &out_a);
    let report_b = generate_example("config.json", &out_b);

    assert_eq!(report_a.authored_pages, 3);
    assert_eq!(report_a.operation_pages, 2);
    assert_eq!(report_a.model_pages, 9);
    assert_eq!(report_b.operation_pages, report_a.operation_pages);
    assert_eq!(report_b.model_pages, report_a.model_pages);
    assert_eq!(file_map(&out_a), file_map(&out_b));

    let manifest: Value = serde_json::from_slice(
        &fs::read(out_a.join("_data/akibiyori-manifest.json")).expect("manifest"),
    )
    .expect("manifest JSON");
    assert_eq!(
        manifest["operation_routes"]
            .as_object()
            .expect("operations")
            .len(),
        2
    );
    assert_eq!(
        manifest["model_routes"].as_object().expect("models").len(),
        9
    );
    for route in [
        "/reference/read-observation/",
        "/reference/list-instruments/",
        "/reference/models/catalog/ObservationEnvelope/",
        "/reference/models/catalog/Observation/",
        "/reference/models/catalog/ObservationBase/",
        "/reference/models/catalog/PhotometricObservation/",
        "/reference/models/catalog/SpectroscopicObservation/",
        "/reference/models/catalog/Instrument/",
        "/reference/models/catalog/Calibration/",
        "/reference/models/catalog/ScalarValue/",
        "/reference/models/catalog/ObservationGroup/",
        "/docs/reading-an-observation/",
    ] {
        assert!(
            manifest["content_source_files"].get(route).is_some(),
            "missing route {route}"
        );
    }
    let guide = generated_source(&out_a, "/docs/reading-an-observation/");
    for fact in [
        "read-observation",
        "ObservationEnvelope",
        "PhotometricObservation",
        "ObservationBase",
        "Instrument",
        "Calibration",
        "calibration_epoch",
    ] {
        assert!(guide.contains(fact), "guide should explain {fact}");
    }
    let scalar = generated_source(&out_a, "/reference/models/catalog/ScalarValue/");
    let concise = concise_schema_view(&scalar);
    for fact in [
        "Label",
        "Sequence",
        "Signal",
        "Enabled",
        "minLength",
        "minimum",
    ] {
        assert!(concise.contains(fact), "concise alternatives retain {fact}");
    }
}

#[test]
fn synthetic_contract_keeps_composition_refs_and_effective_parameters() {
    let temp = TempDir::new().expect("synthetic root");
    let mut spec = json!({
        "openapi":"3.0.3",
        "security":[{"bearer":[]}],
        "paths":{
            "/thing/{id}":{
                "parameters":[{"$ref":"#/components/parameters/a~1b~0c"}],
                "get":{
                    "operationId":"read-thing",
                    "security":[],
                    "parameters":[{"name":"id","in":"path","required":true,"description":"operation override","schema":{"type":"string"}}],
                    "responses":{
                        "200":{"description":"json","content":{"application/json":{"schema":{"$ref":"#/components/schemas/Combined"}}}},
                        "202":{"description":"text","content":{"text/plain":{"schema":{"type":"string"}}}}
                    }
                },
                "put":{
                    "operationId":"update-thing",
                    "requestBody":{"$ref":"#/components/requestBodies/ThingRequest"},
                    "responses":{"204":{"$ref":"#/components/responses/ThingResponse"}}
                }
            }
        },
        "components":{
            "parameters":{"a/b~c":{"name":"id","in":"path","required":true,"description":"path base","schema":{"type":"string"}}},
            "requestBodies":{"ThingRequest":{"description":"reusable request","content":{"application/json":{"schema":{"$ref":"#/components/schemas/Combined"}}}}},
            "responses":{"ThingResponse":{"description":"reusable response","content":{"application/json":{"schema":{"$ref":"#/components/schemas/Combined"}}}}},
            "securitySchemes":{"bearer":{"type":"http","scheme":"bearer"}},
            "schemas":{
                "Combined":{
                    "type":"object",
                    "properties":{
                        "id":{"type":"string"},
                        "child":{"type":"object","properties":{"id":{"type":"integer"},"a/b~":{"type":"string"}},"required":["id"]},
                        "self":{"$ref":"#/components/schemas/Combined"},
                        "map":{"type":"object","additionalProperties":{"type":"string"}},
                        "list":{"type":"array","items":{"type":"object","properties":{"id":{"type":"integer"}}}}
                    },
                    "required":["id"],
                    "allOf":[{"type":"object","properties":{"own":{"type":"boolean"}}}],
                    "oneOf":[{"type":"string"},{"$ref":"#/components/schemas/Combined"}],
                    "anyOf":[{"type":"integer"},{"type":"null"}],
                    "x-display-note":"retained extension"
                }
            }
        }
    });
    spec["paths"]["/thing/{id}"]["parameters"][0]["$ref"] =
        json!("#/components/parameters/a~1b~0c");
    let config = synthetic_config(
        &temp.path().join("input"),
        &spec,
        "# Reference\n\nLiteral: `{{ 4 | plus: 1 }}`\n",
        "/reference/",
    );
    let out = temp.path().join("generated");
    let report = generate(&config, &out, "").expect("synthetic generate");
    assert_eq!(report.operation_pages, 2);
    assert_eq!(report.model_pages, 1);
    assert_eq!(report.diagnostics.len(), 1);
    assert!(report.diagnostics[0].pointer.contains("x-display-note"));

    let root_facts_spec = json!({
        "openapi":"3.0.0","paths":{},"components":{"schemas":{"RootFacts":{
            "type":"string","title":"Root title","description":"Root description",
            "enum":["first","second"],"minLength":2
        }}}
    });
    let root_facts_config = synthetic_config(
        &temp.path().join("root-facts"),
        &root_facts_spec,
        "# Reference\n",
        "/reference/",
    );
    let root_facts_output = temp.path().join("root-facts-source");
    generate(&root_facts_config, &root_facts_output, "").expect("root schema facts");
    let root_facts = generated_source(&root_facts_output, "/reference/models/test/RootFacts/");
    let concise_root = concise_schema_view(&root_facts);
    for fact in [
        "Root title",
        "Root description",
        "enum",
        "first",
        "second",
        "minLength",
    ] {
        assert!(
            concise_root.contains(fact),
            "missing root schema fact {fact}"
        );
    }

    let model = generated_source(&out, "/reference/models/test/Combined/");
    assert!(model.contains("All schemas must apply"));
    assert!(model.contains("Exactly one schema must apply"));
    assert!(model.contains("One or more schemas must apply"));
    assert!(model.contains("retained extension"));
    assert!(model.contains("field-232f636f6d706f6e656e74732f736368656d61732f436f6d62696e65642f70726f706572746965732f6368696c642f70726f706572746965732f6964"));
    assert!(model.contains("Additional properties"));
    assert!(model.contains("Array items"));
    assert!(model.contains("field-232f636f6d706f6e656e74732f736368656d61732f436f6d62696e65642f70726f706572746965732f6368696c642f70726f706572746965732f617e31627e30"));
    let operation = generated_source(&out, "/reference/read-thing/");
    assert!(operation.contains("operation override"));
    assert!(!operation.contains("<p>path base</p>"));
    assert!(operation.contains("Status 200") && operation.contains("Status 202"));
    assert!(operation.contains("application/json") && operation.contains("text/plain"));
    assert!(operation.contains("All schemas must apply") || operation.contains("Combined"));
    assert!(operation.contains("Security alternatives are ORed"));
    assert!(operation.contains("<pre><code>[]</code></pre>"));
    let update = generated_source(&out, "/reference/update-thing/");
    assert!(update.contains("reusable request"));
    assert!(update.contains("Required: <strong>false</strong> (default)"));
    assert!(update.contains("reusable response"));
    assert!(update.contains("Combined"));
    let diagnostics: Value = serde_json::from_slice(
        &fs::read(out.join("_data/akibiyori-diagnostics.json")).expect("diagnostics"),
    )
    .expect("diagnostic JSON");
    assert_eq!(diagnostics.as_array().expect("diagnostic list").len(), 1);
}

#[test]
fn real_native_columns_keep_parameters_auth_choices_schema_context_and_sample_limits() {
    let temp = TempDir::new().expect("columns controls temp root");
    let spec = json!({
        "openapi":"3.1.0",
        "security":[{"bearer":[]},{"key":[]}],
        "paths":{
            "/thing/{id}":{
                "parameters":[{"name":"id","in":"path","required":true,"description":"path base value","schema":{"type":"string"}}],
                "get":{
                    "operationId":"read-thing",
                    "security":[],
                    "parameters":[{"name":"id","in":"path","required":true,"description":"operation override value","schema":{"type":"string"}},{"name":"filter","in":"query","description":"filter description","schema":{"type":"string"}},{"name":"tag","in":"query","description":"Shared tag prose","schema":{"type":"string","description":"Shared tag prose","default":"blue"}},{"name":"limit","in":"query","description":"Limit parameter prose","schema":{"type":"integer","format":"int32","description":"Limit schema prose","default":0,"const":1,"enum":[0,1]}},{"name":"enabled","in":"query","schema":{"type":"boolean","default":false,"const":false,"enum":[false,true]}},{"name":"nullable","in":"query","schema":{"default":null,"const":null,"enum":[null]}},{"name":"accepts-all","in":"query","schema":true},{"name":"accepts-none","in":"query","schema":false},{"name":"payload","in":"query","content":{"application/json":{"schema":{"type":"array","items":{"type":"string"},"minItems":0}},"text/plain":{"schema":{"type":"string","default":"plain"}}}},{"name":"untyped","in":"header","schema":{}},{"name":"tree","in":"query","schema":{"type":"object","properties":{"label":{"$ref":"#/components/schemas/NestedParameterTarget"}}}},{"name":"sibling","in":"query","schema":{"$ref":"#/components/schemas/UntypedParameterTarget","type":"integer","default":0}},{"$ref":"#/components/parameters/ReusableFilter"}],
                    "responses":{
                        "200":{"description":"success","content":{"application/json":{"schema":{"$ref":"#/components/schemas/ReadThing"}},"text/plain":{"schema":{"type":"string"}}}},
                        "202":{"description":"accepted","content":{"application/json":{"schema":{"type":"string"}}}}
                    }
                }
            },
            "/thing":{
                "post":{
                    "operationId":"create-thing",
                    "requestBody":{"required":true,"content":{"application/json":{"schema":{"$ref":"#/components/schemas/WriteThing"}}}},
                    "responses":{"201":{"description":"created","content":{"application/json":{"schema":{"$ref":"#/components/schemas/ReadThing"}}}}}
                }
            }
        },
        "webhooks":{"events":{
                "post":{
                    "operationId":"event-hook",
                    "requestBody":{"content":{"application/json":{"schema":{"type":"object","properties":{"event":{"type":"string"}}}}}},
                    "responses":{"204":{"description":"received"}}
                }
            }
        },
        "components":{
            "securitySchemes":{"bearer":{"type":"http","scheme":"bearer","bearerFormat":"opaque"},"key":{"type":"apiKey","in":"header","name":"X-Reading-Key"}},
            "parameters":{"ReusableFilter":{"name":"alias","in":"query","description":"Aliased Parameter Object","style":"simple","explode":false,"schema":{"type":"string","default":"alias-value"}}},
            "schemas":{
                "Label":{"type":"string","description":"A referenced label"},
                "NestedParameterTarget":{"type":"object","description":"Nested parameter target","properties":{"value":{"type":"string"}}},
                "UntypedParameterTarget":{"description":"Target with no declared type"},
                "ReadThing":{"type":"object","required":["id"],"properties":{"id":{"type":"integer","minimum":5},"label":{"$ref":"#/components/schemas/Label"},"parameterModel":{"$ref":"#/components/schemas/Parameter"},"secret":{"type":"string","writeOnly":true},"choice":{"oneOf":[{"type":"string","title":"Text choice"},{"type":"integer","title":"Integer choice"}]},"children":{"type":"array","items":{"$ref":"#/components/schemas/Label"}},"attributes":{"type":"object","additionalProperties":{"type":"string"}}}},
                "Parameter":{"type":"object","description":"Standalone model named Parameter","properties":{"owned":{"type":"string"}}},
                "WriteThing":{"type":"object","required":["name","secret"],"properties":{"name":{"type":"string"},"createdAt":{"type":"string","readOnly":true},"secret":{"type":"string","writeOnly":true},"label":{"$ref":"#/components/schemas/Label"},"extra":{"type":"object","additionalProperties":{"type":"string"}}}}
            }
        }
    });
    let config = synthetic_config(
        &temp.path().join("input"),
        &spec,
        "# Reference\n",
        "/reference/",
    );
    let mut config_value: Value =
        serde_json::from_slice(&fs::read(&config).expect("read config")).expect("config JSON");
    config_value["reference"] = json!({"layout":"columns"});
    fs::write(
        &config,
        serde_json::to_vec_pretty(&config_value).expect("serialize columns config"),
    )
    .expect("write columns config");
    let mut options = BuildOptions::new(&config, temp.path().join("native-build"));
    options.cobalt = native_program("COBALT", "cobalt");
    options.pagefind = native_program("PAGEFIND", "pagefind");
    let report = build(&options).expect("real Cobalt and Pagefind columns output");

    let read = fs::read_to_string(report.served_dir.join("reference/read-thing/index.html"))
        .expect("read GET operation");
    let parameter_start = read
        .find("<section class=\"operation-section\"><h2>Parameters</h2>")
        .unwrap();
    let parameter_end = parameter_start
        + read[parameter_start..]
            .find("</section></section>")
            .unwrap()
        + "</section></section>".len();
    let parameter_cards = &read[parameter_start..parameter_end];
    let id_card = parameter_card(&read, "id");
    assert!(id_card.contains("parameter-requirement required\">Required</span>"));
    assert!(parameter_cards.contains("operation override value"));
    assert!(!parameter_cards.contains("path base value"));
    assert!(parameter_cards.contains("filter description"));
    assert!(read.contains("No authentication is required;"));
    let read_auth = &read[..read
        .find("<section class=\"operation-section\"><h2>Request Body")
        .unwrap_or(read.len())];
    assert!(!read_auth.contains("aria-label=\"Authentication alternative\""));
    assert!(read.contains("data-choice-label=\"200\""));
    assert!(read.contains("data-choice-label=\"202\""));
    assert!(read.contains("aria-label=\"HTTP status\""));
    assert!(read.contains("<label class=\"response-choice-label\"><span>HTTP status</span>"));
    assert!(
        read.contains("<select data-choice-select disabled aria-label=\"HTTP status\"></select>")
    );
    assert!(read.contains("data-media-label=\"text/plain\""));
    assert!(read.contains("oneOf (2)"));
    assert!(read.contains("oneOf alternative 1"));
    assert!(read.contains("A referenced label"));
    assert!(read.contains("Additional property values"));
    assert!(
        read.contains("class=\"schema-nested property-nested-inline\"")
            && read.contains("<span class=\"property-type\">array</span>"),
        "{read}"
    );
    assert!(!read.contains("data-property-name=\"secret\""));
    assert!(read.contains("Example unavailable"));
    assert!(read.contains("minimum=5"), "{read}");
    assert!(
        read.contains("#/components/schemas/ReadThing/properties/id/minimum"),
        "{read}"
    );
    assert!(!read.contains("&quot;id&quot;: 0"));

    let create = fs::read_to_string(report.served_dir.join("reference/create-thing/index.html"))
        .expect("read POST operation");
    assert!(create.contains("data-choice-label=\"bearer\""));
    assert!(create.contains("data-choice-label=\"key\""));
    assert!(create.contains("aria-label=\"Authorization requirement\""));
    assert!(create.contains("Authorization: Bearer &lt;token&gt;"));
    assert!(create.contains("bearerFormat"));
    assert!(create.contains("X-Reading-Key"));
    assert!(create.contains("data-property-name=\"secret\""));
    assert!(!create.contains("data-property-name=\"createdAt\""));
    assert!(create.contains("data-property-name=\"label\""));
    assert!(!create.contains("data-media-select"));
    assert!(!create.contains("aria-label=\"HTTP status\""));

    let tag_card = parameter_card(&read, "tag");
    assert!(!tag_card.contains("class=\"parameter-serialization\""));
    assert!(tag_card.contains("<h3><code>tag</code> <span>query</span></h3>"));
    assert!(tag_card.contains("parameter-requirement optional\">Optional</span>"));
    assert_eq!(
        parameter_primary_value(tag_card)
            .matches("Shared tag prose")
            .count(),
        1,
        "identical Parameter and schema descriptions are shown once in the primary value"
    );
    assert_eq!(
        parameter_primary_value(tag_card)
            .matches("<h4>Value</h4>")
            .count(),
        1
    );
    assert!(tag_card.contains("Parameter source"));
    assert!(tag_card.contains("Parameter definition"));
    assert!(tag_card.contains("Parameter JSON"));
    let source_group = tag_card
        .split_once("<details class=\"parameter-source\"")
        .expect("Parameter source group")
        .1;
    assert!(source_group.contains("schema-source-details"));
    assert!(!parameter_primary_value(tag_card).contains("schema-source-details"));
    let tag_parameter_json = json!({
        "name":"tag",
        "in":"query",
        "description":"Shared tag prose",
        "schema":{"type":"string","description":"Shared tag prose","default":"blue"}
    });
    assert_eq!(
        source_code_for_caption(source_group, "Parameter JSON"),
        escape_html_for_test(
            &serde_json::to_string_pretty(&tag_parameter_json)
                .expect("serialize expected Parameter JSON"),
        )
    );
    assert_eq!(
        source_code_for_caption(source_group, "Schema JSON"),
        escape_html_for_test(
            &serde_json::to_string_pretty(&json!({
                "type":"string","description":"Shared tag prose","default":"blue"
            }))
            .expect("serialize expected schema JSON"),
        )
    );

    let limit_card = parameter_card(&read, "limit");
    let limit_value = parameter_primary_value(limit_card);
    assert!(limit_value.contains("<strong>Type</strong>: <code>integer</code>"));
    assert!(limit_value.contains("<strong>Format</strong>: <code>int32</code>"));
    assert_eq!(limit_value.matches("Limit parameter prose").count(), 1);
    assert_eq!(limit_value.matches("Limit schema prose").count(), 1);
    assert!(limit_value.contains("<code>default</code>: <code>0</code>"));
    assert!(limit_value.contains("<code>const</code>: <code>1</code>"));
    assert!(limit_value.contains("<code>enum</code>: <code>[0,1]</code>"));

    let enabled_value = parameter_primary_value(parameter_card(&read, "enabled"));
    assert!(enabled_value.contains("<code>default</code>: <code>false</code>"));
    assert!(enabled_value.contains("<code>const</code>: <code>false</code>"));

    let nullable_value = parameter_primary_value(parameter_card(&read, "nullable"));
    assert!(nullable_value.contains("<code>default</code>: <code>null</code>"));
    assert!(nullable_value.contains("<code>const</code>: <code>null</code>"));
    assert!(nullable_value.contains("<code>enum</code>: <code>[null]</code>"));

    let payload = parameter_card(&read, "payload");
    assert!(payload.contains("data-parameter-media=\"application/json\""));
    assert!(payload.contains("data-parameter-media=\"text/plain\""));
    let payload_source = payload
        .split_once("<details class=\"parameter-source\"")
        .expect("content Parameter source group")
        .1;
    assert_eq!(
        payload_source
            .matches("class=\"parameter-media-source\"")
            .count(),
        2
    );
    assert_eq!(
        parameter_primary_value(payload)
            .matches("<h4>Value</h4>")
            .count(),
        1
    );

    let untyped_value = parameter_primary_value(parameter_card(&read, "untyped"));
    assert!(untyped_value.contains("Type</strong>: Not declared in this schema."));
    assert!(!untyped_value.contains("<code>object</code>"));

    let sibling = parameter_card(&read, "sibling");
    let sibling_value = parameter_primary_value(sibling);
    assert!(sibling_value.contains("Type</strong>: Not declared in this schema."));
    assert!(!sibling_value.contains("<strong>Type</strong>: <code>integer</code>"));
    let sibling_source = sibling
        .split_once("<details class=\"parameter-source\"")
        .expect("reference sibling source group")
        .1;
    assert!(sibling_source.contains("Applicable OpenAPI 3.1 reference siblings"));
    assert!(sibling_source.contains("&quot;type&quot;: &quot;integer&quot;"));

    let tree = parameter_card(&read, "tree");
    let tree_value = parameter_primary_value(tree);
    assert_eq!(tree_value.matches("schema-source-details").count(), 1);
    assert!(
        tree.split_once("<details class=\"parameter-source\"")
            .expect("root source group for nested schema")
            .1
            .contains("schema-source-details")
    );

    let alias = parameter_card(&read, "alias");
    assert!(alias.contains("Aliased Parameter Object"));
    let serialization = alias
        .split_once("<div class=\"parameter-serialization\">")
        .expect("explicit style/explode group")
        .1
        .split_once("</div>")
        .expect("serialization group closes")
        .0;
    assert!(serialization.contains("<p>Serialization style: <code>simple</code></p>"));
    assert!(serialization.contains("<p>Explode: false</p>"));
    assert!(
        !alias[..alias
            .find("<div class=\"parameter-serialization\">")
            .unwrap()]
            .contains("Serialization style:")
    );
    let alias_source = alias
        .split_once("<details class=\"parameter-source\"")
        .expect("aliased Parameter source group")
        .1;
    assert!(alias_source.contains("Reference chain"));
    assert!(alias_source.contains("#/components/parameters/ReusableFilter"));

    for (name, accepts, expected_parameter) in [
        (
            "accepts-all",
            "accepts all instances",
            json!({"name":"accepts-all","in":"query","schema":true}),
        ),
        (
            "accepts-none",
            "accepts no instances",
            json!({"name":"accepts-none","in":"query","schema":false}),
        ),
    ] {
        let card = parameter_card(&read, name);
        let primary = parameter_primary_value(card);
        assert_eq!(primary.matches("Boolean schema:").count(), 1, "{name}");
        assert!(
            primary.contains(&format!("Boolean schema: {accepts}")),
            "{name}: {primary}"
        );
        let source = card
            .split_once("<details class=\"parameter-source\"")
            .expect("Boolean Parameter source group")
            .1;
        let schema_json = source_code_for_caption(source, "Schema JSON");
        let expected_schema = &expected_parameter["schema"];
        assert_eq!(
            schema_json,
            escape_html_for_test(
                &serde_json::to_string_pretty(&expected_schema).expect("serialize Boolean schema")
            )
        );
        assert_eq!(
            source_code_for_caption(source, "Parameter JSON"),
            escape_html_for_test(
                &serde_json::to_string_pretty(&expected_parameter)
                    .expect("serialize Boolean Parameter")
            )
        );
    }

    let manifest: Value = serde_json::from_slice(
        &fs::read(report.source_dir.join("_data/akibiyori-manifest.json"))
            .expect("read native manifest"),
    )
    .expect("manifest JSON");
    let model_route = manifest["model_routes"]
        .as_object()
        .expect("model routes")
        .values()
        .filter_map(Value::as_str)
        .find(|route| route.ends_with("/Parameter/"))
        .expect("standalone Parameter model route");
    let root_model = fs::read_to_string(
        report
            .served_dir
            .join(model_route.trim_start_matches('/'))
            .join("index.html"),
    )
    .expect("read root standalone model named Parameter");
    assert!(!root_model.contains("parameter-schema-card"));
    assert!(root_model.contains("<div class=\"schema-fields-header\"><h3>Parameter</h3>"));
    assert!(root_model.contains("data-property-name=\"owned\""));

    let mut prefix_options = BuildOptions::new(&config, temp.path().join("prefix-build"));
    prefix_options.base_path = "/parameter-prefix".to_owned();
    prefix_options.cobalt = native_program("COBALT", "cobalt");
    prefix_options.pagefind = native_program("PAGEFIND", "pagefind");
    let prefix = build(&prefix_options).expect("real prefixed Cobalt and Pagefind columns build");
    let prefix_read = fs::read_to_string(prefix.served_dir.join("reference/read-thing/index.html"))
        .expect("read prefixed GET operation");
    let prefix_tag = parameter_card(&prefix_read, "tag");
    assert_eq!(
        parameter_primary_value(prefix_tag)
            .matches("Shared tag prose")
            .count(),
        1
    );
    assert!(prefix_tag.contains("<summary>Parameter source</summary>"));
    assert!(prefix_read.contains("aria-label=\"HTTP status\""));
    let prefix_model = fs::read_to_string(
        prefix
            .served_dir
            .join(model_route.trim_start_matches('/'))
            .join("index.html"),
    )
    .expect("read prefixed standalone model named Parameter");
    assert!(!prefix_model.contains("parameter-schema-card"));
    assert!(prefix_model.contains("<div class=\"schema-fields-header\"><h3>Parameter</h3>"));
    assert!(prefix_model.contains("data-property-name=\"owned\""));

    let webhook = fs::read_to_string(report.served_dir.join("reference/event-hook/index.html"))
        .expect("read webhook operation");
    assert!(webhook.contains("caller-configured destination"));
    assert!(webhook.contains("Webhook: events"));
    assert!(!webhook.contains("curl --request"));

    let stylesheet = fs::read_to_string(report.served_dir.join("css/akibiyori.css"))
        .expect("read Parameter component stylesheet");
    assert!(stylesheet.contains(".example-card-header { display: flex; min-height: var(--aki-example-header-block); align-items: center; gap: .5rem; padding: 0 var(--aki-example-code-padding-inline);"));
    assert!(stylesheet.contains(".bodyless-request-note { margin: 0; padding: .5rem var(--aki-example-code-padding-inline); }"));
    assert!(stylesheet.contains(".parameter-card {"));
    assert!(stylesheet.contains(".response-choice-label {"));
}

#[test]
fn real_native_kubernetes_specimen_preserves_source_population_and_data_fields() {
    let temp = TempDir::new().expect("Kubernetes specimen build root");
    let config = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/kubernetes/config.json");
    let mut options = BuildOptions::new(&config, temp.path().join("kubernetes-build"));
    options.cobalt = native_program("COBALT", "cobalt");
    options.pagefind = native_program("PAGEFIND", "pagefind");
    let report = build(&options).expect("actual Kubernetes Cobalt and Pagefind build");

    assert_eq!(report.generation.authored_pages, 3);
    assert_eq!(report.generation.operation_pages, 13);
    assert_eq!(report.generation.model_pages, 41);
    assert!(assert_model_field_links_resolve(&report.served_dir, "") >= 1);
    let manifest: Value = serde_json::from_slice(
        &fs::read(report.source_dir.join("_data/akibiyori-manifest.json"))
            .expect("Kubernetes manifest"),
    )
    .expect("valid Kubernetes manifest JSON");
    let operation_routes = manifest["operation_routes"].as_object().unwrap();
    assert_eq!(operation_routes.len(), 13);
    assert_eq!(manifest["model_routes"].as_object().unwrap().len(), 41);
    let mut operation_html = String::new();
    for route in operation_routes.values().filter_map(Value::as_str) {
        operation_html.push_str(
            &fs::read_to_string(
                report
                    .served_dir
                    .join(route.trim_start_matches('/'))
                    .join("index.html"),
            )
            .expect("rendered operation page"),
        );
    }
    for media_type in [
        "*/*",
        "application/apply-patch+cbor",
        "application/apply-patch+yaml",
        "application/cbor",
        "application/cbor-seq",
        "application/json",
        "application/json-patch+json",
        "application/json;stream=watch",
        "application/merge-patch+json",
        "application/strategic-merge-patch+json",
        "application/vnd.kubernetes.protobuf",
        "application/vnd.kubernetes.protobuf;stream=watch",
        "application/yaml",
    ] {
        assert!(
            operation_html.contains(&format!("data-media-label=\"{media_type}\"")),
            "source media label {media_type:?} remains visible"
        );
    }
    for status in ["200", "201", "202", "401"] {
        assert!(
            operation_html.contains(&format!("data-choice-label=\"{status}\"")),
            "source response status {status} remains visible"
        );
    }

    let create_route =
        manifest["operation_routes"]["createApiextensionsV1CustomResourceDefinition"]
            .as_str()
            .expect("Create CustomResourceDefinition route");
    let create = fs::read_to_string(
        report
            .served_dir
            .join(create_route.trim_start_matches('/'))
            .join("index.html"),
    )
    .expect("rendered Create CustomResourceDefinition page");
    let wildcard = example_variant_for_media(&create, "*/*");
    assert!(wildcard.contains("data-example-unavailable=\"true\""));
    assert!(wildcard.contains("does not encode JSON schema values as that media type"));
    assert!(!wildcard.contains("data-code-label=\"cURL\""));
    assert!(!wildcard.contains("--header 'Content-Type: */*'"));
    assert!(create.contains("data-media-label=\"application/json\""));
    assert!(create.contains("data-media-label=\"application/cbor\""));
    assert!(create.contains("data-media-label=\"application/vnd.kubernetes.protobuf\""));
    assert!(create.contains("data-media-label=\"application/yaml\""));

    let model_route = manifest["model_routes"][
        "apiextensions:io.k8s.apiextensions-apiserver.pkg.apis.apiextensions.v1.JSONSchemaProps"
    ]
    .as_str()
    .expect("JSONSchemaProps model route");
    let model = fs::read_to_string(
        report
            .served_dir
            .join(model_route.trim_start_matches('/'))
            .join("index.html"),
    )
    .expect("rendered JSONSchemaProps model page");
    for field in [
        "$ref",
        "$schema",
        "oneOf",
        "anyOf",
        "not",
        "allOf",
        "properties",
        "default",
    ] {
        assert!(
            model.contains(&format!("data-property-name=\"{field}\"")),
            "JSONSchemaProps data field {field:?} remains a field"
        );
    }
    assert!(model.contains("Specification Draft 4"));
    assert!(model.contains("Original schema JSON"));

    let validation_route = manifest["model_routes"]["apiextensions:io.k8s.apiextensions-apiserver.pkg.apis.apiextensions.v1.CustomResourceValidation"]
        .as_str()
        .expect("CustomResourceValidation model route");
    let validation = fs::read_to_string(
        report
            .served_dir
            .join(validation_route.trim_start_matches('/'))
            .join("index.html"),
    )
    .expect("rendered CustomResourceValidation model page");
    assert!(validation.contains("data-property-name=\"openAPIV3Schema\""));
    assert!(validation.contains("All schemas must apply"));
    assert!(validation.contains(
        "#/components/schemas/io.k8s.apiextensions-apiserver.pkg.apis.apiextensions.v1.CustomResourceValidation/properties/openAPIV3Schema/allOf/0"
    ));
    assert!(validation.contains(
        "href=\"/reference/models/apiextensions/io.k8s.apiextensions-apiserver.pkg.apis.apiextensions.v1.JSONSchemaProps/\""
    ));

    for (property, source_pointer) in [
        (
            "definitions",
            "#/components/schemas/io.k8s.apiextensions-apiserver.pkg.apis.apiextensions.v1.JSONSchemaProps/properties/definitions/additionalProperties",
        ),
        (
            "properties",
            "#/components/schemas/io.k8s.apiextensions-apiserver.pkg.apis.apiextensions.v1.JSONSchemaProps/properties/properties/additionalProperties",
        ),
    ] {
        let start = model
            .find(&format!("data-property-name=\"{property}\""))
            .expect("map field is rendered");
        let next = model[start + 1..]
            .find("data-property-name=\"")
            .map(|offset| start + 1 + offset)
            .unwrap_or(model.len());
        let field = &model[start..next];
        assert!(
            field.contains("Additional properties"),
            "{property}: {field}"
        );
        assert!(field.contains(source_pointer), "{property}: {field}");
        assert!(field.contains("JSONSchemaProps"), "{property}: {field}");
    }
    let not_start = model
        .find("data-property-name=\"not\"")
        .expect("not data field is rendered");
    let not_end = model[not_start + 1..]
        .find("data-property-name=\"")
        .map(|offset| not_start + 1 + offset)
        .unwrap_or(model.len());
    let not_field = &model[not_start..not_end];
    assert!(not_field.contains("JSONSchemaProps"), "{not_field}");
    assert!(not_field.contains("/properties/not"), "{not_field}");
    assert!(!not_field.contains("schema-composition"), "{not_field}");
    assert!(model.contains("Schema reading stopped at its bounded depth, node, or cycle guard"));
    assert!(model.contains("schema-expansion-note"));

    assert!(create.contains("class=\"schema-composition\""));
    assert!(create.contains("Additional property values"));
    assert!(create.contains("Schema reading stopped at its bounded depth, node, or cycle guard"));

    let mut prefix_options =
        BuildOptions::new(&config, temp.path().join("kubernetes-prefix-build"));
    prefix_options.base_path = "/kubernetes-reference".to_owned();
    prefix_options.cobalt = native_program("COBALT", "cobalt");
    prefix_options.pagefind = native_program("PAGEFIND", "pagefind");
    let prefix =
        build(&prefix_options).expect("actual Kubernetes prefix Cobalt and Pagefind build");
    assert_eq!(prefix.generation.operation_pages, 13);
    assert_eq!(prefix.generation.model_pages, 41);
    assert!(assert_model_field_links_resolve(&prefix.served_dir, "/kubernetes-reference") >= 1);
}

fn example_variant_for_media<'a>(html: &'a str, media_type: &str) -> &'a str {
    let marker = format!("data-media-type=\"{media_type}\"");
    let at = html
        .find(&marker)
        .unwrap_or_else(|| panic!("example variant for {media_type:?} is rendered"));
    let start = html[..at]
        .rfind("<section class=\"example-variant")
        .expect("example variant start");
    let mut cursor = start;
    let mut depth = 0usize;
    loop {
        let next_open = html[cursor..]
            .find("<section")
            .map(|offset| cursor + offset);
        let next_close = html[cursor..]
            .find("</section>")
            .map(|offset| cursor + offset);
        match (next_open, next_close) {
            (Some(open), Some(close)) if open < close => {
                depth += 1;
                cursor = open + "<section".len();
            }
            (_, Some(close)) => {
                depth -= 1;
                cursor = close + "</section>".len();
                if depth == 0 {
                    return &html[start..cursor];
                }
            }
            _ => panic!("example variant closes"),
        }
    }
}

fn visible_text(fragment: &str) -> String {
    let mut text = String::new();
    let mut in_tag = false;
    for character in fragment.chars() {
        match character {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => text.push(character),
            _ => {}
        }
    }
    text.replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

#[test]
fn native_examples_only_derive_and_offer_curl_for_concrete_json_media() {
    let temp = TempDir::new().expect("media eligibility temp root");
    let spec = json!({
        "openapi":"3.0.0",
        "info":{"title":"Media eligibility","version":"1"},
        "components":{"schemas":{}},
        "paths":{
            "/json":{"post":{"operationId":"createJson","requestBody":{"required":true,"content":{
                "application/json":{"schema":{"type":"object","properties":{"name":{"type":"string"}}}},
                "model/gltf+json":{"schema":{"type":"object","properties":{"asset":{"type":"string"}}}}
            }},"responses":{"204":{"description":"accepted"}}}},
            "/cbor-derived":{"post":{"operationId":"createCborDerived","requestBody":{"required":true,"content":{
                "application/cbor":{"schema":{"type":"object","properties":{"name":{"type":"string"}}}}
            }},"responses":{"204":{"description":"accepted"}}}},
            "/cbor-provided":{"post":{"operationId":"createCborProvided","requestBody":{"required":true,"content":{
                "application/cbor":{"schema":{"type":"object","properties":{"name":{"type":"string"}}},"example":{"name":"source-value"}}
            }},"responses":{"204":{"description":"accepted"}}}},
            "/wildcard":{"post":{"operationId":"createWildcard","requestBody":{"required":true,"content":{
                "*/*":{"schema":{"type":"object","properties":{"name":{"type":"string"}}}},
                "application/*+json":{"schema":{"type":"object","properties":{"name":{"type":"string"}}}}
            }},"responses":{"204":{"description":"accepted"}}}}
        }
    });
    let config = synthetic_config(
        &temp.path().join("input"),
        &spec,
        "# Reference\n",
        "/reference/",
    );
    let mut config_value: Value =
        serde_json::from_slice(&fs::read(&config).expect("read config")).expect("config JSON");
    config_value["reference"] = json!({"layout":"columns"});
    fs::write(
        &config,
        serde_json::to_vec_pretty(&config_value).expect("serialize config"),
    )
    .expect("write columns config");

    let mut options = BuildOptions::new(&config, temp.path().join("native-build"));
    options.cobalt = native_program("COBALT", "cobalt");
    options.pagefind = native_program("PAGEFIND", "pagefind");
    let report = build(&options).expect("actual native media eligibility build");

    let json_html = fs::read_to_string(report.served_dir.join("reference/createJson/index.html"))
        .expect("read JSON operation");
    assert!(json_html.contains("data-media-label=\"application/json\""));
    assert!(json_html.contains("data-code-label=\"cURL\""));
    assert!(json_html.contains("data-media-label=\"model/gltf+json\""));
    assert!(json_html.contains("data-code-label=\"cURL\""));
    assert!(json_html.contains("Content-Type"));
    assert!(json_html.contains("model/gltf+json"));

    let cbor_derived = fs::read_to_string(
        report
            .served_dir
            .join("reference/createCborDerived/index.html"),
    )
    .expect("read schema-only CBOR operation");
    assert!(cbor_derived.contains("data-media-label=\"application/cbor\""));
    assert!(cbor_derived.contains("data-example-unavailable=\"true\""));
    assert!(cbor_derived.contains("does not encode JSON schema values as that media type"));
    assert!(cbor_derived.contains("/requestBody/content/application~1cbor/schema"));
    assert!(!cbor_derived.contains("data-code-label=\"cURL\""));
    assert!(!cbor_derived.contains("data-code-panel"));

    let cbor_provided = fs::read_to_string(
        report
            .served_dir
            .join("reference/createCborProvided/index.html"),
    )
    .expect("read source-provided CBOR operation");
    assert!(cbor_provided.contains("data-example-provided=\"true\""));
    assert!(cbor_provided.contains("data-code-label=\"Source value (JSON)\""));
    assert!(cbor_provided.contains("aria-label=\"Source value (JSON) example code\""));
    assert!(cbor_provided.contains("JSON representation of the source value"));
    assert!(cbor_provided.contains("source-value"));
    assert!(!cbor_provided.contains("data-code-label=\"cURL\""));
    assert!(!cbor_provided.contains("--header 'Content-Type: application/cbor'"));

    let wildcard = fs::read_to_string(
        report
            .served_dir
            .join("reference/createWildcard/index.html"),
    )
    .expect("read wildcard operations");
    assert!(wildcard.contains("data-media-label=\"*/*\""));
    assert!(wildcard.contains("data-media-label=\"application/*+json\""));
    assert_eq!(
        wildcard
            .matches("data-example-unavailable=\"true\"")
            .count(),
        2
    );
    assert!(!wildcard.contains("data-code-label=\"cURL\""));
}

#[test]
fn native_bodyless_path_requests_use_metadata_without_fabricating_payloads() {
    let temp = TempDir::new().expect("bodyless request temp root");
    let mut paths = serde_json::Map::new();
    for method in [
        "get", "put", "post", "delete", "options", "head", "patch", "trace",
    ] {
        let operation_id = format!("method{method}");
        let operation = json!({
            "operationId": operation_id,
            "parameters":[{"name":"id","in":"path","required":true,"schema":{"type":"string"}}],
            "responses":{"204":{"description":"accepted"}}
        });
        let mut path_item = serde_json::Map::new();
        path_item.insert(method.to_owned(), operation);
        paths.insert(
            format!("/methods/{method}/{{id}}"),
            Value::Object(path_item),
        );
    }

    let mut ordered_responses = serde_json::Map::new();
    ordered_responses.insert(
        "0200".to_owned(),
        json!({"description":"not a valid three-digit response status","content":{"application/x-invalid-status":{"example":{"wrong":true}}}}),
    );
    ordered_responses.insert(
        "201".to_owned(),
        json!({"description":"empty success content","content":{}}),
    );
    ordered_responses.insert(
        "404".to_owned(),
        json!({"description":"missing","content":{"application/problem+json":{"example":{"title":"missing"}}}}),
    );
    ordered_responses.insert(
        "2XX".to_owned(),
        json!({"$ref":"#/components/responses/Preferred"}),
    );
    ordered_responses.insert(
        "200".to_owned(),
        json!({"description":"later success","content":{"application/json":{"example":{"later":true}}}}),
    );
    let mut limited_responses = serde_json::Map::new();
    limited_responses.insert(
        "200".to_owned(),
        json!({"description":"not synthesized","content":{"application/json":{"schema":{"type":"array","minItems":2,"uniqueItems":true,"items":{"type":"string"}}}}}),
    );
    paths.insert(
        "/ordered-response".to_owned(),
        json!({"get":{"operationId":"readOrderedResponse","responses":Value::Object(ordered_responses)}}),
    );
    paths.insert(
        "/limited-response".to_owned(),
        json!({"get":{"operationId":"readLimitedResponse","responses":Value::Object(limited_responses)}}),
    );
    paths.insert(
        "/unsafe-accept".to_owned(),
        json!({"get":{"operationId":"readUnsafeAccept","responses":{"200":{"description":"unsafe first","content":{"bad\rmedia":{"example":"first"},"application/json":{"example":{"later":true}}}}}}}),
    );
    paths.insert(
        "/non-ascii-accept".to_owned(),
        json!({"get":{"operationId":"readNonAsciiAccept","responses":{"200":{"description":"non-ASCII first","content":{"application/é":{"example":"first"},"application/json":{"example":{"later":true}}}}}}}),
    );
    paths.insert(
        "/no-success".to_owned(),
        json!({"get":{"operationId":"readNoSuccess","responses":{"404":{"description":"missing","content":{"application/json":{"example":{"error":true}}}},"3XX":{"description":"redirect","content":{"text/plain":{"example":"redirect"}}}}}}),
    );
    paths.insert(
        "/path-server/{id}".to_owned(),
        json!({"servers":[{"url":"https://path.example/{tenant}"}],"parameters":[{"name":"id","in":"path","required":true,"schema":{"type":"string"}}],"get":{"operationId":"readPathServer","responses":{"200":{"description":"ok","content":{"text/plain":{"example":"ok"}}}}}}),
    );
    paths.insert(
        "/quoted/{id}".to_owned(),
        json!({"servers":[{"url":"https://path-should-not-win.example/{pathTenant}"}],"parameters":[{"name":"id","in":"path","required":true,"schema":{"type":"string"}}],"get":{"operationId":"readQuotedServer","servers":[{"url":"-https://operation.example/{tenant}'"}],"responses":{"200":{"description":"ok","content":{"text/plain":{"example":"ok"}}}}}}),
    );
    paths.insert(
        "/fallback".to_owned(),
        json!({"servers":[],"get":{"operationId":"readFallback","responses":{"204":{"description":"accepted"}}}}),
    );
    paths.insert(
        "/unsafe-url".to_owned(),
        json!({"get":{"operationId":"readUnsafeUrl","servers":[{"url":"https://unsafe.example/line\nbreak"}],"responses":{"200":{"description":"ok","content":{"application/json":{"example":{"ok":true}}}}}}}),
    );
    paths.insert(
        "/anonymous".to_owned(),
        json!({"get":{"operationId":"readAnonymous","security":[{}],"responses":{"204":{"description":"accepted"}}}}),
    );
    paths.insert(
        "/no-auth".to_owned(),
        json!({"get":{"operationId":"readNoAuth","security":[],"responses":{"204":{"description":"accepted"}}}}),
    );
    paths.insert(
        "/oauth".to_owned(),
        json!({"get":{"operationId":"readOAuth","security":[{"oauth":[]}],"responses":{"204":{"description":"accepted"}}}}),
    );
    paths.insert(
        "/and-auth".to_owned(),
        json!({"get":{"operationId":"readAndAuth","security":[{"oauth":[],"apiKey":[]}],"responses":{"204":{"description":"accepted"}}}}),
    );
    paths.insert(
        "/empty-content".to_owned(),
        json!({"post":{"operationId":"postEmptyContent","requestBody":{"content":{}},"responses":{"200":{"description":"ok","content":{"application/json":{"example":{"ok":true}}}}}}}),
    );
    paths.insert(
        "/cbor-body".to_owned(),
        json!({"post":{"operationId":"postCborBody","requestBody":{"required":true,"content":{"application/cbor":{"schema":{"type":"object","properties":{"value":{"type":"string"}}}}}},"responses":{"204":{"description":"accepted"}}}}),
    );
    paths.insert(
        "/min-items-body".to_owned(),
        json!({"post":{"operationId":"postMinItemsBody","requestBody":{"required":true,"content":{"application/json":{"schema":{"type":"array","minItems":2,"uniqueItems":true,"items":{"type":"string"}}}}},"responses":{"204":{"description":"accepted"}}}}),
    );
    paths.insert(
        "/callback-parent".to_owned(),
        json!({"post":{"operationId":"createCallbackParent","requestBody":{"required":true,"content":{"application/json":{"schema":{"type":"object","properties":{"callbackUrl":{"type":"string"}}}}}},"callbacks":{"notice":{"{$request.body#/callbackUrl}":{"get":{"responses":{"204":{"description":"accepted"}}}}}},"responses":{"204":{"description":"accepted"}}}}),
    );

    let spec = json!({
        "openapi":"3.1.0",
        "info":{"title":"Bodyless request controls","version":"1"},
        "servers":[{"url":"https://root.example/{version}"}],
        "security":[{"bearer":[]}],
        "paths":Value::Object(paths),
        "webhooks":{"notice":{"post":{"responses":{"204":{"description":"accepted"}}}}},
        "components":{
            "responses":{"Preferred":{"description":"first successful response","content":{
                " \ttext/plain; charset=utf-8 \t":{"schema":{"type":"string"}},
                "application/json":{"example":{"preferred":true}}
            }}},
            "securitySchemes":{
                "bearer":{"type":"http","scheme":"bearer"},
                "oauth":{"type":"oauth2","flows":{"clientCredentials":{"tokenUrl":"https://auth.example/token","scopes":{}}}},
                "apiKey":{"type":"apiKey","in":"header","name":"X-Key"}
            },
            "schemas":{}
        }
    });
    let config = synthetic_config(
        &temp.path().join("input"),
        &spec,
        "# Reference\n",
        "/reference/",
    );
    let mut config_value: Value =
        serde_json::from_slice(&fs::read(&config).expect("read config")).expect("config JSON");
    config_value["reference"] = json!({"layout":"columns"});
    fs::write(
        &config,
        serde_json::to_vec_pretty(&config_value).expect("serialize config"),
    )
    .expect("write columns config");

    let invalid_config = synthetic_config(
        &temp.path().join("invalid-empty-body-input"),
        &json!({
            "openapi":"3.1.0",
            "info":{"title":"Invalid empty body","version":"1"},
            "paths":{"/invalid":{"post":{"operationId":"postInvalidEmptyBody","requestBody":{},"responses":{"204":{"description":"accepted"}}}}},
            "components":{"schemas":{}}
        }),
        "# Invalid input\n",
        "/reference/",
    );
    let invalid_output = temp.path().join("invalid-empty-body-output");
    let invalid = generate(&invalid_config, &invalid_output, "")
        .expect_err("an empty requestBody object is invalid instead of bodyless");
    assert!(
        invalid
            .to_string()
            .contains("needs an object content field")
    );
    assert!(
        !invalid_output.exists(),
        "invalid empty body writes no output"
    );

    let build_site = |output: PathBuf, base_path: &str| {
        let mut options = BuildOptions::new(&config, output);
        options.base_path = base_path.to_owned();
        options.cobalt = native_program("COBALT", "cobalt");
        options.pagefind = native_program("PAGEFIND", "pagefind");
        build(&options).expect("actual native bodyless request Cobalt and Pagefind build")
    };
    let root = build_site(temp.path().join("root-build"), "");
    let prefix = build_site(temp.path().join("prefix-build"), "/bodyless-prefix");

    for report in [&root, &prefix] {
        for method in [
            "GET", "PUT", "POST", "DELETE", "OPTIONS", "HEAD", "PATCH", "TRACE",
        ] {
            let operation_id = format!("method{}", method.to_ascii_lowercase());
            let html = fs::read_to_string(
                report
                    .served_dir
                    .join(format!("reference/{operation_id}/index.html")),
            )
            .expect("rendered bodyless method");
            let request = example_variant_for_media(&html, "");
            let code_at = request
                .find("<section data-code-panel data-code-label=\"cURL\">")
                .expect("bodyless command panel");
            let code_end = code_at
                + request[code_at..]
                    .find("</section>")
                    .expect("closed bodyless command panel")
                + "</section>".len();
            let command = visible_text(&request[code_at..code_end]);
            assert!(request.contains("data-example-provided=\"false\""));
            assert!(request.contains("data-example-unavailable=\"false\""));
            assert_eq!(request.matches("data-code-panel").count(), 1);
            assert!(!request.contains("data-code-label=\"JSON\""));
            assert!(command.contains("--globoff --url 'https://root.example/{version}/methods/"));
            assert!(command.contains("/{id}'"));
            assert!(!command.contains("--data"));
            assert!(!command.contains("--json"));
            assert!(!command.contains("Content-Type"));
            if method == "HEAD" {
                assert!(command.starts_with("curl --head --globoff"));
            } else {
                assert!(command.starts_with(&format!("curl --request {method} --globoff")));
            }
        }

        let ordered = fs::read_to_string(
            report
                .served_dir
                .join("reference/readOrderedResponse/index.html"),
        )
        .expect("ordered response metadata operation");
        let request = example_variant_for_media(&ordered, "");
        let command = visible_text(request);
        assert!(command.contains("--header 'Accept: text/plain; charset=utf-8'"));
        assert!(command.contains("first successful response (2XX)"));
        assert!(command.contains("fixed independently of the on-page authorization choice"));
        assert!(command.contains("Authorization: Bearer <token>"));
        assert!(ordered.contains("No request body is declared for this operation."));

        let limited = fs::read_to_string(
            report
                .served_dir
                .join("reference/readLimitedResponse/index.html"),
        )
        .expect("limited response operation");
        let request = example_variant_for_media(&limited, "");
        assert!(request.contains("data-example-unavailable=\"false\""));
        assert!(limited.contains("data-example-origin>Derived</summary>"));
        assert!(limited.contains("data-example-origin>Unavailable</summary>"));
        assert!(limited.contains("uniqueItems=true supports only zero or one derived item."));

        let unsafe_accept = fs::read_to_string(
            report
                .served_dir
                .join("reference/readUnsafeAccept/index.html"),
        )
        .expect("unsafe response media operation");
        let request = example_variant_for_media(&unsafe_accept, "");
        let request_text = visible_text(request);
        assert!(request_text.contains("so no Accept header is included"));
        assert!(!request_text.contains("--header 'Accept:"));

        let non_ascii_accept = fs::read_to_string(
            report
                .served_dir
                .join("reference/readNonAsciiAccept/index.html"),
        )
        .expect("non-ASCII response media operation");
        let request = example_variant_for_media(&non_ascii_accept, "");
        let request_text = visible_text(request);
        assert!(request_text.contains("so no Accept header is included"));
        assert!(!request_text.contains("--header 'Accept:"));

        let no_success =
            fs::read_to_string(report.served_dir.join("reference/readNoSuccess/index.html"))
                .expect("no successful response operation");
        let request = example_variant_for_media(&no_success, "");
        assert!(visible_text(request).contains("No successful response with nonempty content"));
        assert!(!visible_text(request).contains("--header 'Accept:"));

        let path_override = fs::read_to_string(
            report
                .served_dir
                .join("reference/readPathServer/index.html"),
        )
        .expect("path server override operation");
        assert!(
            visible_text(example_variant_for_media(&path_override, ""))
                .contains("--url 'https://path.example/{tenant}/path-server/{id}'")
        );
        let operation_override = fs::read_to_string(
            report
                .served_dir
                .join("reference/readQuotedServer/index.html"),
        )
        .expect("operation server override operation");
        let operation_command = visible_text(example_variant_for_media(&operation_override, ""));
        assert!(
            operation_command
                .contains("--url '-https://operation.example/{tenant}'\\''/quoted/{id}'")
        );
        assert!(operation_command.contains("Replace server variables"));
        let fallback =
            fs::read_to_string(report.served_dir.join("reference/readFallback/index.html"))
                .expect("empty server override fallback operation");
        assert!(
            visible_text(example_variant_for_media(&fallback, ""))
                .contains("--url 'https://api.example.invalid/fallback'")
        );

        let unsafe_url =
            fs::read_to_string(report.served_dir.join("reference/readUnsafeUrl/index.html"))
                .expect("unsafe selected URL operation");
        let request = example_variant_for_media(&unsafe_url, "");
        assert!(request.contains("data-example-unavailable=\"true\""));
        assert!(request.contains("safe single-line command is unavailable"));
        assert!(!request.contains("data-code-panel"));
        assert!(!visible_text(request).contains("line\nbreak"));

        for (route, expected_note) in [
            (
                "readAnonymous",
                "first declared authorization alternative is anonymous",
            ),
            ("readOAuth", "Add credentials for oauth"),
            ("readAndAuth", "Add credentials for oauth + apiKey"),
        ] {
            let html = fs::read_to_string(
                report
                    .served_dir
                    .join(format!("reference/{route}/index.html")),
            )
            .expect("read security operation");
            let request = example_variant_for_media(&html, "");
            let text = visible_text(request);
            assert!(text.contains(expected_note), "{route}: {text}");
            assert!(!text.contains("Authorization: Bearer"), "{route}: {text}");
        }
        let no_auth = fs::read_to_string(report.served_dir.join("reference/readNoAuth/index.html"))
            .expect("read security override operation");
        let no_auth_request = example_variant_for_media(&no_auth, "");
        assert!(!visible_text(no_auth_request).contains("Authorization: Bearer"));

        for operation in ["postEmptyContent", "postCborBody", "postMinItemsBody"] {
            let html = fs::read_to_string(
                report
                    .served_dir
                    .join(format!("reference/{operation}/index.html")),
            )
            .expect("read declared-body control operation");
            assert!(!html.contains("bodyless-request-example"), "{operation}");
            assert!(!html.contains("Metadata-derived request"), "{operation}");
        }
        let empty_content = fs::read_to_string(
            report
                .served_dir
                .join("reference/postEmptyContent/index.html"),
        )
        .expect("read empty request content control");
        assert!(
            empty_content.contains(
                "A request body is declared, but it has no usable request media examples."
            )
        );
        assert!(!empty_content.contains("No request body is declared for this operation."));
        let cbor_body =
            fs::read_to_string(report.served_dir.join("reference/postCborBody/index.html"))
                .expect("read non-JSON request body control");
        assert!(cbor_body.contains("data-example-unavailable=\"true\""));
        assert!(!cbor_body.contains("data-code-label=\"cURL\""));
        let min_items_body = fs::read_to_string(
            report
                .served_dir
                .join("reference/postMinItemsBody/index.html"),
        )
        .expect("read unavailable JSON request body control");
        assert!(
            min_items_body.contains("uniqueItems=true supports only zero or one derived item.")
        );
        assert!(!min_items_body.contains("bodyless-request-example"));

        let parent = fs::read_to_string(
            report
                .served_dir
                .join("reference/createCallbackParent/index.html"),
        )
        .expect("read callback parent and reader");
        let callback_start = parent
            .find("class=\"operation-section callback-readers\"")
            .expect("callback reader section");
        let callback_end = parent[callback_start..]
            .find("<section class=\"operation-section\"><h2>Operation source</h2>")
            .map(|offset| callback_start + offset)
            .unwrap_or(parent.len());
        let callback_html = &parent[callback_start..callback_end];
        assert!(callback_html.contains("data-callback-reader"));
        assert!(!callback_html.contains("data-code-label=\"cURL\""));

        let webhook = fs::read_to_string(
            report
                .served_dir
                .join("reference/webhook-notice-post/index.html"),
        )
        .expect("read bodyless webhook operation");
        assert!(!webhook.contains("data-code-label=\"cURL\""));
        assert!(webhook.contains("not a callable URL here"));
    }
}

#[test]
fn native_response_examples_keep_raw_media_separate_from_status_panel_keys() {
    let temp = TempDir::new().expect("response media temp root");
    let spec = json!({
        "openapi":"3.0.0",
        "info":{"title":"Response media identity","version":"1"},
        "components":{"schemas":{}},
        "paths":{
            "/read-response-media":{"get":{
                "operationId":"readResponseMedia",
                "responses":{
                    "200":{"description":"JSON response","content":{
                        "application/json; charset=utf-8":{"example":{"kind":"json"}}
                    }},
                    "201":{"description":"JSON-based response","content":{
                        "model/gltf+json":{"example":{"kind":"gltf"}}
                    }},
                    "202":{"description":"Opaque response","content":{
                        "application/cbor; version=1":{"example":{"kind":"cbor"}}
                    }}
                }
            }}
        }
    });
    let config = synthetic_config(
        &temp.path().join("input"),
        &spec,
        "# Reference\n",
        "/reference/",
    );
    let mut config_value: Value =
        serde_json::from_slice(&fs::read(&config).expect("read config")).expect("config JSON");
    config_value["reference"] = json!({"layout":"columns"});
    fs::write(
        &config,
        serde_json::to_vec_pretty(&config_value).expect("serialize config"),
    )
    .expect("write columns config");

    let mut options = BuildOptions::new(&config, temp.path().join("native-build"));
    options.cobalt = native_program("COBALT", "cobalt");
    options.pagefind = native_program("PAGEFIND", "pagefind");
    let report = build(&options).expect("actual native response media build");
    let html = fs::read_to_string(
        report
            .served_dir
            .join("reference/readResponseMedia/index.html"),
    )
    .expect("read response media operation");

    let json = example_variant_for_media(&html, "200:application/json; charset=utf-8");
    let json_text = visible_text(json);
    assert!(json.contains("data-code-label=\"JSON\""), "{json}");
    assert!(json_text.contains("\"kind\": \"json\""), "{json_text}");
    assert!(!json.contains("Source value (JSON)"), "{json}");
    assert!(
        !json.contains("JSON representation of the source value"),
        "{json}"
    );

    let gltf = example_variant_for_media(&html, "201:model/gltf+json");
    let gltf_text = visible_text(gltf);
    assert!(gltf.contains("data-code-label=\"JSON\""), "{gltf}");
    assert!(gltf_text.contains("\"kind\": \"gltf\""), "{gltf_text}");
    assert!(!gltf.contains("Source value (JSON)"), "{gltf}");
    assert!(
        !gltf.contains("JSON representation of the source value"),
        "{gltf}"
    );

    let cbor = example_variant_for_media(&html, "202:application/cbor; version=1");
    let cbor_text = visible_text(cbor);
    assert!(
        cbor.contains("data-code-label=\"Source value (JSON)\""),
        "{cbor}"
    );
    assert!(cbor_text.contains("\"kind\": \"cbor\""), "{cbor_text}");
    assert!(
        cbor_text.contains("JSON representation of the source value, not an encoding of application/cbor; version=1"),
        "{cbor_text}"
    );
    assert!(!cbor_text.contains("202:application/cbor"), "{cbor_text}");
    let request = example_variant_for_media(&html, "");
    assert!(request.contains("data-code-label=\"cURL\""), "{request}");
    assert!(visible_text(request).contains("--header 'Accept: application/json; charset=utf-8'"));
    assert!(!json.contains("data-code-label=\"cURL\""), "{json}");
    assert!(!gltf.contains("data-code-label=\"cURL\""), "{gltf}");
    assert!(!cbor.contains("data-code-label=\"cURL\""), "{cbor}");
}

#[test]
fn native_samples_apply_direction_across_reference_chains_and_keep_media_examples_opaque() {
    let temp = TempDir::new().expect("direction-chain temp root");
    let spec = json!({
        "openapi":"3.1.1",
        "paths":{
            "/direction":{
                "post":{
                    "operationId":"write-direction",
                    "description":"See [authority](https:///example.test/x).",
                    "requestBody":{"required":true,"description":"Write a direction value","content":{"application/json":{"schema":{"$ref":"#/components/schemas/WriteEntity"}}}},
                    "responses":{"200":{"description":"Read a direction value","content":{"application/json":{"schema":{"$ref":"#/components/schemas/ReadEntity"}}}}}
                }
            },
            "/opaque":{
                "post":{
                    "operationId":"write-opaque-example",
                    "requestBody":{"required":true,"content":{"application/json":{
                        "schema":{"type":"object","properties":{"directRead":{"type":"string","readOnly":true},"directWrite":{"type":"string","writeOnly":true}}},
                        "example":{"directRead":"opaque-read","directWrite":"opaque-write"}
                    }}},
                    "responses":{"204":{"description":"Accepted"}}
                }
            },
            "/bounded":{
                "post":{
                    "operationId":"bounded-sample",
                    "requestBody":{"required":true,"content":{"application/json":{"schema":{
                        "type":"object","required":["value"],"properties":{"value":{"$ref":"#/components/schemas/BoundRoot"}}
                    }}}},
                    "responses":{"204":{"description":"Accepted"}}
                }
            }
        },
        "components":{"schemas":{
            "ReadRoot":{"$ref":"#/components/schemas/ReadMiddle"},
            "ReadMiddle":{"$ref":"#/components/schemas/ReadLeaf","readOnly":true},
            "ReadLeaf":{"type":"string"},
            "WriteRoot":{"$ref":"#/components/schemas/WriteMiddle"},
            "WriteMiddle":{"$ref":"#/components/schemas/WriteLeaf","writeOnly":true},
            "WriteLeaf":{"type":"string"},
            "BoundRoot":{"$ref":"#/components/schemas/BoundLeaf","minimum":5},
            "BoundLeaf":{"type":"integer"},
            "WriteEntity":{"type":"object","required":["directRead","chainedRead","directWrite","chainedWrite"],"properties":{
                "directRead":{"type":"string","readOnly":true,"example":"ignored-direct-read"},
                "chainedRead":{"$ref":"#/components/schemas/ReadRoot","example":"ignored-chained-read"},
                "directWrite":{"type":"string","writeOnly":true,"example":"included-direct-write"},
                "chainedWrite":{"$ref":"#/components/schemas/WriteRoot"}
            }},
            "ReadEntity":{"type":"object","properties":{
                "directRead":{"type":"string","readOnly":true,"example":"included-direct-read"},
                "chainedRead":{"$ref":"#/components/schemas/ReadRoot"},
                "directWrite":{"type":"string","writeOnly":true,"example":"ignored-direct-write"},
                "chainedWrite":{"$ref":"#/components/schemas/WriteRoot"}
            }}
        }}
    });
    let config = synthetic_config(
        &temp.path().join("input"),
        &spec,
        "# Reference\n",
        "/reference/",
    );
    let mut config_value: Value =
        serde_json::from_slice(&fs::read(&config).expect("read direction config"))
            .expect("direction config JSON");
    config_value["reference"] = json!({"layout":"columns"});
    fs::write(
        &config,
        serde_json::to_vec_pretty(&config_value).expect("serialize direction config"),
    )
    .expect("write direction config");
    let mut options = BuildOptions::new(&config, temp.path().join("native-build"));
    options.cobalt = native_program("COBALT", "cobalt");
    options.pagefind = native_program("PAGEFIND", "pagefind");
    let report = build(&options).expect("actual native directional examples build");

    let create = fs::read_to_string(
        report
            .served_dir
            .join("reference/write-direction/index.html"),
    )
    .expect("read directional Create HTML");
    assert!(create.contains("authority"), "{create}");
    assert!(
        !create.contains("href=\"https:///example.test/x\""),
        "{create}"
    );
    let request_start = create
        .find("<section class=\"operation-section\"><h2>Request Body</h2>")
        .expect("request body section");
    let response_start = create[request_start..]
        .find("<section class=\"operation-section\"><h2>Response Body</h2>")
        .map(|offset| request_start + offset)
        .expect("response section after request body");
    let request_schema = &create[request_start..response_start];
    let response_schema = &create[response_start..];
    assert!(request_schema.contains("data-property-name=\"directWrite\""));
    assert!(request_schema.contains("data-property-name=\"chainedWrite\""));
    assert!(!request_schema.contains("data-property-name=\"directRead\""));
    assert!(!request_schema.contains("data-property-name=\"chainedRead\""));
    assert!(!request_schema.contains("class=\"property-examples\""));
    assert!(response_schema.contains("data-property-name=\"directRead\""));
    assert!(response_schema.contains("data-property-name=\"chainedRead\""));
    assert!(!response_schema.contains("data-property-name=\"directWrite\""));
    assert!(!response_schema.contains("data-property-name=\"chainedWrite\""));
    let request_json = example_json_panel(&create, "Example Request");
    assert!(request_json.contains("directWrite"), "{request_json}");
    assert!(request_json.contains("chainedWrite"), "{request_json}");
    assert!(
        request_json.contains("included-direct-write"),
        "{request_json}"
    );
    assert!(!request_json.contains("directRead"), "{request_json}");
    assert!(!request_json.contains("chainedRead"), "{request_json}");
    let response_json = example_json_panel(&create, "Example Response");
    assert!(response_json.contains("directRead"), "{response_json}");
    assert!(response_json.contains("chainedRead"), "{response_json}");
    assert!(
        response_json.contains("included-direct-read"),
        "{response_json}"
    );
    assert!(!response_json.contains("directWrite"), "{response_json}");
    assert!(!response_json.contains("chainedWrite"), "{response_json}");

    let opaque = fs::read_to_string(
        report
            .served_dir
            .join("reference/write-opaque-example/index.html"),
    )
    .expect("read opaque example HTML");
    let opaque_json = example_json_panel(&opaque, "Example Request");
    assert!(opaque_json.contains("opaque-read"), "{opaque_json}");
    assert!(opaque_json.contains("opaque-write"), "{opaque_json}");
    assert!(opaque.contains("data-example-provided=\"true\""));

    let bounded = fs::read_to_string(
        report
            .served_dir
            .join("reference/bounded-sample/index.html"),
    )
    .expect("read bounded sample HTML");
    assert!(
        bounded.contains("data-property-name=\"value\""),
        "{bounded}"
    );
    assert!(
        bounded.contains("Cannot derive a sample satisfying minimum=5 without a source value."),
        "{bounded}"
    );
    assert!(
        bounded.contains("#/components/schemas/BoundRoot/minimum"),
        "{bounded}"
    );
    assert!(bounded.contains("data-example-origin>Unavailable</summary>"));
    assert!(bounded.contains("data-example-unavailable=\"true\""));
    assert!(!bounded.contains("data-code-panel"), "{bounded}");
}

#[test]
fn native_formatted_placeholders_are_finite_and_preserve_source_values() {
    for (version, expect_sibling_bound) in [("3.0.3", false), ("3.1.1", true)] {
        let temp = TempDir::new().expect("formatted examples temp root");
        let mut spec = json!({
            "openapi":version,
            "info":{"title":"Formatted reading samples","version":"1"},
            "paths":{
                "/formats":{"post":{
                    "operationId":"formatted-samples",
                    "requestBody":{"required":true,"content":{"application/json":{"schema":{
                        "type":"object","required":["uuid","dateTime","uri","int32","int64"],
                        "properties":{
                            "uuid":{"type":"string","format":"uuid"},
                            "dateTime":{"type":"string","format":"date-time"},
                            "uri":{"type":"string","format":"uri"},
                            "int32":{"type":"integer","format":"int32"},
                            "int64":{"type":"integer","format":"int64"}
                        }
                    }}}},
                    "responses":{"200":{"description":"ok","content":{"application/json":{"schema":{
                        "type":"string","format":"uuid","example":"not-a-uuid"
                    }}}}}
                }},
                "/bounded":{"get":{"operationId":"bounded-formatted","responses":{"200":{"description":"ok","content":{"application/json":{"schema":{"$ref":"#/components/schemas/UuidWithBound"}}}}}}},
                "/mixed":{"get":{"operationId":"mixed-formats","responses":{"200":{"description":"ok","content":{"application/json":{"schema":{"$ref":"#/components/schemas/MixedFormat"}}}}}}},
                "/pattern":{"get":{"operationId":"pattern-format","responses":{"200":{"description":"ok","content":{"application/json":{"schema":{"type":"string","format":"uuid","pattern":"^[0-9a-f-]+$"}}}}}}},
                "/unknown":{"get":{"operationId":"unknown-format","responses":{"200":{"description":"ok","content":{"application/json":{"schema":{"type":"string","format":"hostname"}}}}}}},
                "/numeric-bound":{"get":{"operationId":"numeric-format-bound","responses":{"200":{"description":"ok","content":{"application/json":{"schema":{"type":"integer","format":"int32","minimum":1}}}}}}}
            },
            "components":{"schemas":{
                "UuidLeaf":{"type":"string","format":"uuid","minLength":1},
                "UuidWithBound":{"$ref":"#/components/schemas/UuidLeaf","minLength":32,"maxLength":35},
                "MixedFormat":{"$ref":"#/components/schemas/UuidLeaf","format":"uri"}
            }}
        });
        spec["paths"]["/minimum"] = json!({"get":{"operationId":"minimum-formatted","responses":{"200":{"description":"ok","content":{"application/json":{"schema":{"$ref":"#/components/schemas/UuidWithMinimum"}}}}}}});
        spec["paths"]["/wrong-type"] = json!({"get":{"operationId":"wrong-format-type","responses":{"200":{"description":"bad","content":{"application/json":{"schema":{"type":"integer","format":"uuid"}}}}}}});
        spec["components"]["schemas"]["UuidWithMinimum"] =
            json!({"$ref":"#/components/schemas/UuidLeaf","minLength":37,"maxLength":40});
        let config = synthetic_config(
            &temp.path().join("input"),
            &spec,
            "# Reference\n",
            "/reference/",
        );
        let mut config_value: Value =
            serde_json::from_slice(&fs::read(&config).expect("read formatted config"))
                .expect("formatted config JSON");
        config_value["reference"] = json!({"layout":"columns"});
        fs::write(
            &config,
            serde_json::to_vec_pretty(&config_value).expect("serialize formatted config"),
        )
        .expect("write formatted config");

        let build_site = |name: &str, base_path: &str| {
            let mut options = BuildOptions::new(&config, temp.path().join(format!("{name}-build")));
            options.base_path = base_path.to_owned();
            options.cobalt = native_program("COBALT", "cobalt");
            options.pagefind = native_program("PAGEFIND", "pagefind");
            build(&options).expect("actual native formatted example build")
        };
        let root = build_site("root", "");
        let prefix = build_site("prefix", "/formatted-prefix");
        let expected = json!({
            "uuid":"00000000-0000-4000-8000-000000000000",
            "dateTime":"2000-01-01T00:00:00Z",
            "uri":"https://example.invalid/resource",
            "int32":0,
            "int64":0
        });
        for report in [&root, &prefix] {
            let html = fs::read_to_string(
                report
                    .served_dir
                    .join("reference/formatted-samples/index.html"),
            )
            .expect("read formatted request/response HTML");
            let request_panel = example_json_panel(&html, "Example Request");
            let request_text =
                visible_text(request_panel.split_once('>').expect("JSON panel opening").1);
            let request = serde_json::from_str::<Value>(request_text.trim())
                .unwrap_or_else(|error| panic!("formatted request JSON {request_text:?}: {error}"));
            assert_eq!(request, expected);
            let response = visible_text(example_json_panel(&html, "Example Response"));
            assert!(response.contains("not-a-uuid"), "{response}");
            assert!(html.contains("data-example-provided=\"true\""));

            let bounded = fs::read_to_string(
                report
                    .served_dir
                    .join("reference/bounded-formatted/index.html"),
            )
            .expect("read bounded formatted response");
            if !expect_sibling_bound {
                let bounded_panel = example_json_panel(&bounded, "Example Response");
                assert!(
                    bounded.contains("deterministic uuid reading placeholder"),
                    "{bounded}"
                );
                assert!(bounded_panel.contains("00000000-0000-4000-8000-000000000000"));
            } else {
                assert!(
                    bounded.contains("fixed uuid reading placeholder does not satisfy"),
                    "{bounded}"
                );
                assert!(
                    bounded.contains("#/components/schemas/UuidWithBound/maxLength"),
                    "{bounded}"
                );
                assert!(bounded.contains("data-example-unavailable=\"true\""));
            }
            let minimum = fs::read_to_string(
                report
                    .served_dir
                    .join("reference/minimum-formatted/index.html"),
            )
            .expect("read minimum-bound formatted response");
            if expect_sibling_bound {
                assert!(
                    minimum.contains("fixed uuid reading placeholder does not satisfy"),
                    "{minimum}"
                );
                assert!(
                    minimum.contains("#/components/schemas/UuidWithMinimum/minLength"),
                    "{minimum}"
                );
                assert!(minimum.contains("data-example-unavailable=\"true\""));
            } else {
                assert!(
                    minimum.contains("deterministic uuid reading placeholder"),
                    "{minimum}"
                );
                assert!(
                    minimum.contains("00000000-0000-4000-8000-000000000000"),
                    "{minimum}"
                );
            }
            for (route, operation, pointer) in [
                (
                    "pattern",
                    "pattern-format",
                    "#/paths/~1pattern/get/responses/200/content/application~1json/schema/pattern",
                ),
                (
                    "unknown",
                    "unknown-format",
                    "#/paths/~1unknown/get/responses/200/content/application~1json/schema/format",
                ),
                (
                    "wrong-type",
                    "wrong-format-type",
                    "#/paths/~1wrong-type/get/responses/200/content/application~1json/schema/type",
                ),
                (
                    "numeric-bound",
                    "numeric-format-bound",
                    "#/paths/~1numeric-bound/get/responses/200/content/application~1json/schema/minimum",
                ),
            ] {
                let html = fs::read_to_string(
                    report
                        .served_dir
                        .join(format!("reference/{operation}/index.html")),
                )
                .unwrap_or_else(|_| panic!("read {route} formatted failure"));
                assert!(html.contains(pointer), "{route}: {html}");
                assert!(
                    html.contains("data-example-unavailable=\"true\""),
                    "{route}: {html}"
                );
                assert!(
                    !html.contains("data-code-label=\"JSON\""),
                    "{route}: {html}"
                );
            }
            let mixed =
                fs::read_to_string(report.served_dir.join("reference/mixed-formats/index.html"))
                    .expect("read mixed-format response");
            if expect_sibling_bound {
                assert!(mixed.contains("Conflicting schema formats"), "{mixed}");
                assert!(
                    mixed.contains("#/components/schemas/UuidLeaf/format"),
                    "{mixed}"
                );
                assert!(mixed.contains("data-example-unavailable=\"true\""));
            } else {
                assert!(
                    mixed.contains("00000000-0000-4000-8000-000000000000"),
                    "{mixed}"
                );
            }
        }
    }
}

#[test]
fn native_disjoint_object_all_of_collects_fields_once_with_direction_and_guards() {
    let temp = TempDir::new().expect("object allOf temp root");
    let mut deep_branch = json!({"type":"object","properties":{"leaf":{"type":"string"}}});
    for _ in 0..8 {
        deep_branch = json!({"allOf":[deep_branch]});
    }
    let too_many_required = (0..520)
        .map(|index| format!("required{index}"))
        .collect::<Vec<_>>();
    let mut spec = json!({
        "openapi":"3.1.1",
        "info":{"title":"Object conjunction samples","version":"1"},
        "paths":{
            "/composed":{"post":{
                "operationId":"composed-object",
                "requestBody":{"required":true,"content":{"application/json":{"schema":{
                    "allOf":[{"$ref":"#/components/schemas/RequestBase"}],
                    "type":"object","required":["writeOnly"],
                    "properties":{"writeOnly":{"type":"string","writeOnly":true}}
                }}}},
                "responses":{"200":{"description":"ok","content":{"application/json":{"schema":{
                    "allOf":[{"$ref":"#/components/schemas/ResponseBase"}],
                    "type":"object","properties":{"readOnly":{"type":"boolean","readOnly":true}}
                }}}}}
            }},
            "/duplicate":{"get":{"operationId":"duplicate-property","responses":{"200":{"description":"bad","content":{"application/json":{"schema":{"allOf":[
                {"type":"object","properties":{"same":{"type":"string"}}},
                {"type":"object","properties":{"same":{"type":"integer"}}}
            ]}}}}}}},
            "/closed":{"get":{"operationId":"closed-object","responses":{"200":{"description":"bad","content":{"application/json":{"schema":{"allOf":[{"type":"object","additionalProperties":false,"properties":{"name":{"type":"string"}}}]}}}}}}},
            "/unevaluated":{"get":{"operationId":"unevaluated-object","responses":{"200":{"description":"bad","content":{"application/json":{"schema":{"allOf":[{"type":"object","unevaluatedProperties":false}]}}}}}}},
            "/missing-required":{"get":{"operationId":"missing-required","responses":{"200":{"description":"bad","content":{"application/json":{"schema":{"allOf":[{"type":"object","required":["ghost"]}]}}}}}}},
            "/wrong-type":{"get":{"operationId":"wrong-object-type","responses":{"200":{"description":"bad","content":{"application/json":{"schema":{"allOf":[{"type":"string","properties":{"name":{"type":"string"}}}]}}}}}}},
            "/recursive":{"get":{"operationId":"recursive-object","responses":{"200":{"description":"bad","content":{"application/json":{"schema":{"$ref":"#/components/schemas/RecursiveObject"}}}}}}},
            "/boolean-branch":{"get":{"operationId":"boolean-branch","responses":{"200":{"description":"bad","content":{"application/json":{"schema":{"allOf":[false]}}}}}}},
            "/empty-allof":{"get":{"operationId":"empty-allof","responses":{"200":{"description":"bad","content":{"application/json":{"schema":{"type":"object","allOf":[]}}}}}}},
            "/literal-branch":{"get":{"operationId":"literal-branch","responses":{"200":{"description":"bad","content":{"application/json":{"schema":{"allOf":[{"const":{"id":"fixed"}},{"type":"object","properties":{"idText":{"type":"string"}}}]}}}}}}},
            "/direction-branch":{"get":{"operationId":"direction-branch","responses":{"200":{"description":"bad","content":{"application/json":{"schema":{"allOf":[{"type":"object","writeOnly":true,"properties":{"secret":{"type":"string"}}}]}}}}}}},
        },
        "components":{"schemas":{
                "RequestBase":{"$id":"https://example.invalid/request-base","type":"object","required":["id","zeta"],"properties":{"zeta":{"type":"string"},"id":{"$ref":"#/$defs/Integer"},"optional":{"type":"string"}},"$defs":{"Integer":{"type":"integer"}}},
            "ResponseBase":{"type":"object","required":["id"],"properties":{"id":{"type":"integer"},"writeOnly":{"type":"string","writeOnly":true}}},
            "RecursiveObject":{"type":"object","allOf":[{"$ref":"#/components/schemas/RecursiveObject"}]},
            "Never":false
        }}
    });
    spec["paths"]["/reference-to-false"] = json!({"get":{"operationId":"reference-to-false","responses":{"200":{"description":"bad","content":{"application/json":{"schema":{"allOf":[{"$ref":"#/components/schemas/Never","description":"alias note"}]}}}}}}});
    spec["paths"]["/unbound-branch"] = json!({"get":{"operationId":"unbound-branch","responses":{"200":{"description":"bad","content":{"application/json":{"schema":{"allOf":[{}]}}}}}}});
    spec["paths"]["/false-format-reference"] = json!({"get":{"operationId":"false-format-reference","responses":{"200":{"description":"bad","content":{"application/json":{"schema":{"$ref":"#/components/schemas/Never","type":"string","format":"uuid"}}}}}}});
    spec["paths"]["/deep-composition"] = json!({"get":{"operationId":"deep-composition","responses":{"200":{"description":"bad","content":{"application/json":{"schema":{"allOf":[deep_branch]}}}}}}});
    spec["paths"]["/over-budget"] = json!({"get":{"operationId":"over-budget","responses":{"200":{"description":"bad","content":{"application/json":{"schema":{"allOf":[{"type":"object","required":too_many_required}]}}}}}}});
    let config = synthetic_config(
        &temp.path().join("input"),
        &spec,
        "# Reference\n",
        "/reference/",
    );
    let mut config_value: Value =
        serde_json::from_slice(&fs::read(&config).expect("read allOf config"))
            .expect("allOf config JSON");
    config_value["reference"] = json!({"layout":"columns"});
    fs::write(
        &config,
        serde_json::to_vec_pretty(&config_value).expect("serialize allOf config"),
    )
    .expect("write allOf config");
    let build_site = |name: &str, base_path: &str| {
        let mut options = BuildOptions::new(&config, temp.path().join(format!("{name}-build")));
        options.base_path = base_path.to_owned();
        options.cobalt = native_program("COBALT", "cobalt");
        options.pagefind = native_program("PAGEFIND", "pagefind");
        build(&options).expect("actual native object allOf build")
    };
    let root = build_site("root", "");
    let prefix = build_site("prefix", "/allof-prefix");
    for report in [&root, &prefix] {
        let html = fs::read_to_string(
            report
                .served_dir
                .join("reference/composed-object/index.html"),
        )
        .expect("read composed object operation");
        let request_panel = example_json_panel(&html, "Example Request");
        let request_text =
            visible_text(request_panel.split_once('>').expect("request JSON panel").1);
        let request = serde_json::from_str::<Value>(request_text.trim())
            .unwrap_or_else(|error| panic!("request JSON {request_text:?}: {error}"));
        assert_eq!(
            request,
            json!({"writeOnly":"string","zeta":"string","id":0})
        );
        assert!(
            request_text.find("\"zeta\"") < request_text.find("\"id\""),
            "composed properties retain insertion order: {request_text}"
        );
        let response_panel = example_json_panel(&html, "Example Response");
        let response_text = visible_text(
            response_panel
                .split_once('>')
                .expect("response JSON panel")
                .1,
        );
        let response = serde_json::from_str::<Value>(response_text.trim())
            .unwrap_or_else(|error| panic!("response JSON {response_text:?}: {error}"));
        assert_eq!(response, json!({"id":0,"readOnly":false}));
        for (operation, pointer) in [
            ("duplicate-property", "/allOf/1/properties/same"),
            ("closed-object", "/allOf/0/additionalProperties"),
            ("unevaluated-object", "/allOf/0/unevaluatedProperties"),
            ("missing-required", "/allOf/0/required/0"),
            ("wrong-object-type", "/allOf/0/type"),
            ("recursive-object", "/components/schemas/RecursiveObject"),
            ("boolean-branch", "/allOf/0"),
            ("empty-allof", "/allOf"),
            ("literal-branch", "/allOf/0/const"),
            ("direction-branch", "/allOf/0/writeOnly"),
            ("reference-to-false", "/allOf/0"),
            ("unbound-branch", "/allOf"),
            ("false-format-reference", "/components/schemas/Never"),
            ("deep-composition", "/allOf/0/allOf/0"),
            ("over-budget", "/allOf/0/required/"),
        ] {
            let html = fs::read_to_string(
                report
                    .served_dir
                    .join(format!("reference/{operation}/index.html")),
            )
            .unwrap_or_else(|_| panic!("read {operation} allOf failure"));
            assert!(html.contains(pointer), "{operation}: {html}");
            assert!(
                html.contains("data-example-unavailable=\"true\""),
                "{operation}: {html}"
            );
            assert!(
                !html.contains("data-code-label=\"JSON\""),
                "{operation}: {html}"
            );
        }
    }
}

#[test]
fn native_derived_arrays_obey_bounds_uniqueness_and_preserve_provided_values() {
    let temp = TempDir::new().expect("bounded arrays temp root");
    let mut paths = serde_json::Map::new();
    let byte_limit_item = "x".repeat(65_532);
    let over_byte_limit_item = "x".repeat(65_533);
    let escaped_over_byte_limit_item = "\n".repeat(32_767);
    let unicode_over_byte_limit_item = "é".repeat(32_767);
    let comma_over_byte_limit_item = "x".repeat(32_765);
    let node_budget_example = (0..71)
        .map(|index| (format!("field{index}"), json!("value")))
        .collect::<serde_json::Map<String, Value>>();
    let mut deep_array = json!({"type":"string"});
    for _ in 0..9 {
        deep_array = json!({"type":"array","items":deep_array});
    }
    let cases = [
        (
            "min-three",
            json!({"type":"array","minItems":3,"maxItems":3,"items":{"type":"string"}}),
        ),
        (
            "max-sixteen",
            json!({"type":"array","minItems":16,"maxItems":16,"items":{"type":"boolean"}}),
        ),
        (
            "default-one",
            json!({"type":"array","items":{"type":"integer"}}),
        ),
        (
            "min-one",
            json!({"type":"array","minItems":1,"items":{"type":"string"}}),
        ),
        (
            "min-zero",
            json!({"type":"array","minItems":0,"items":{"type":"boolean"}}),
        ),
        (
            "max-one",
            json!({"type":"array","maxItems":1,"items":{"type":"null"}}),
        ),
        (
            "min-two",
            json!({"type":"array","minItems":2,"items":{"type":"string"}}),
        ),
        (
            "unique-false",
            json!({"type":"array","minItems":2,"uniqueItems":false,"items":{"type":"integer"}}),
        ),
        (
            "empty-max-zero",
            json!({"type":"array","maxItems":0,"items":false}),
        ),
        ("empty-unbound", json!({"type":"array","maxItems":0})),
        (
            "empty-unique",
            json!({"type":"array","maxItems":0,"uniqueItems":true,"items":true}),
        ),
        (
            "unique-one",
            json!({"type":"array","minItems":0,"maxItems":1,"uniqueItems":true,"items":{"type":"string"}}),
        ),
        (
            "unique-many",
            json!({"type":"array","minItems":2,"uniqueItems":true,"items":{"type":"string"}}),
        ),
        (
            "over-limit",
            json!({"type":"array","minItems":17,"items":{"type":"string"}}),
        ),
        (
            "huge-bound",
            json!({"type":"array","minItems":u64::MAX,"items":{"type":"string"}}),
        ),
        (
            "malformed-bound",
            json!({"type":"array","minItems":1.5,"items":{"type":"string"}}),
        ),
        (
            "malformed-negative-bound",
            json!({"type":"array","minItems":-1,"items":{"type":"string"}}),
        ),
        (
            "malformed-string-bound",
            json!({"type":"array","maxItems":"two","items":{"type":"string"}}),
        ),
        (
            "contradictory-bounds",
            json!({"type":"array","minItems":3,"maxItems":2,"items":{"type":"string"}}),
        ),
        (
            "unsupported-contains",
            json!({"type":"array","contains":{"type":"string"},"items":{"type":"string"}}),
        ),
        (
            "unsupported-prefix",
            json!({"type":"array","prefixItems":[{"type":"string"}],"items":{"type":"string"}}),
        ),
        (
            "unsupported-unevaluated",
            json!({"type":"array","unevaluatedItems":false,"items":{"type":"string"}}),
        ),
        (
            "unsupported-composition",
            json!({"minItems":3,"anyOf":[{"type":"array","items":{"type":"string"}}]}),
        ),
        (
            "unsupported-type-union",
            json!({"type":["array","null"],"items":{"type":"string"}}),
        ),
        (
            "unsupported-non-string-type",
            json!({"type":42,"minItems":2,"items":{"type":"string"}}),
        ),
        (
            "unsupported-boolean-type",
            json!({"type":true,"minItems":2,"items":{"type":"string"}}),
        ),
        (
            "unsupported-null-type",
            json!({"type":null,"minItems":2,"items":{"type":"string"}}),
        ),
        (
            "malformed-type-properties",
            json!({"type":null,"minItems":2,"properties":{"name":{"type":"string"}},"items":{"type":"string"}}),
        ),
        (
            "unsupported-all-of",
            json!({"type":"array","allOf":[{"minItems":1}],"items":{"type":"string"}}),
        ),
        (
            "unsupported-boolean-items",
            json!({"type":"array","minItems":1,"items":true}),
        ),
        ("deep-array", deep_array),
        (
            "recursive-items",
            json!({"type":"array","minItems":1,"items":{"$ref":"#/components/schemas/RecursiveItem"}}),
        ),
        (
            "referenced-items",
            json!({"type":"array","minItems":2,"items":{"$ref":"#/components/schemas/ArrayItem"}}),
        ),
        (
            "amplified-item",
            json!({"type":"array","minItems":16,"items":{"type":"object","example":(0..40).map(|index| (format!("field{index}"), json!("value"))).collect::<serde_json::Map<String, Value>>()}}),
        ),
        (
            "node-budget-at-limit",
            json!({"type":"array","minItems":7,"items":{"type":"object","example":node_budget_example}}),
        ),
        (
            "byte-limit",
            json!({"type":"array","items":{"type":"string","example":byte_limit_item}}),
        ),
        (
            "byte-over-limit",
            json!({"type":"array","items":{"type":"string","example":over_byte_limit_item}}),
        ),
        (
            "byte-over-limit-escaped",
            json!({"type":"array","items":{"type":"string","example":escaped_over_byte_limit_item}}),
        ),
        (
            "byte-over-limit-unicode",
            json!({"type":"array","items":{"type":"string","example":unicode_over_byte_limit_item}}),
        ),
        (
            "byte-over-limit-comma",
            json!({"type":"array","minItems":2,"items":{"type":"string","example":comma_over_byte_limit_item}}),
        ),
        (
            "provided-large",
            json!({"schema":{"type":"array","minItems":17,"items":{"type":"string"}},"example":(0..20).map(|index| format!("source-{index}-{}", "p".repeat(4_000))).collect::<Vec<_>>()}),
        ),
        (
            "required-array",
            json!({"type":"object","required":["rows"],"properties":{"rows":{"type":"array","minItems":2,"items":{"type":"integer"}}}}),
        ),
        (
            "explicit-object-items",
            json!({"type":"object","properties":{"name":{"type":"string"}},"items":{"type":"integer"}}),
        ),
        (
            "typeless-properties-items",
            json!({"properties":{"name":{"type":"string"}},"items":{"type":"integer"}}),
        ),
    ];
    for (name, schema) in cases {
        let operation_id = name.replace('-', "_");
        let media = if name == "provided-large" {
            schema
        } else {
            json!({"schema":schema})
        };
        paths.insert(
            format!("/{name}"),
            json!({"post":{"operationId":operation_id,"requestBody":{"required":true,"content":{"application/json":media}},"responses":{"204":{"description":"accepted"}}}}),
        );
    }
    paths.insert(
        "/response-array".to_owned(),
        json!({"get":{"operationId":"response_array","responses":{"200":{"description":"rows","content":{"application/json":{"schema":{"type":"array","minItems":2,"items":{"type":"integer"}}}}}}}}),
    );
    paths.insert(
        "/array-directions".to_owned(),
        json!({"post":{"operationId":"array_directions","requestBody":{"required":true,"content":{"application/json":{"schema":{"type":"array","minItems":1,"items":{"type":"object","required":["id"],"properties":{"id":{"type":"string"},"optional":{"type":"boolean"},"responseOnly":{"type":"string","readOnly":true}}}}}}},"responses":{"200":{"description":"rows","content":{"application/json":{"schema":{"type":"array","minItems":1,"items":{"type":"object","properties":{"id":{"type":"string"},"readOnly":{"type":"boolean","readOnly":true},"writeOnly":{"type":"string","writeOnly":true}}}}}}}}}}),
    );
    let spec = json!({
        "openapi":"3.1.0",
        "info":{"title":"Bounded arrays","version":"1"},
        "paths":Value::Object(paths),
        "components":{"schemas":{"ArrayItem":{"type":"string"},"RecursiveItem":{"$ref":"#/components/schemas/RecursiveItem"}}}
    });
    let config = synthetic_config(
        &temp.path().join("input"),
        &spec,
        "# Reference\n",
        "/reference/",
    );
    let mut config_value: Value =
        serde_json::from_slice(&fs::read(&config).expect("read array config"))
            .expect("array config JSON");
    config_value["reference"] = json!({"layout":"columns"});
    fs::write(
        &config,
        serde_json::to_vec_pretty(&config_value).expect("serialize array config"),
    )
    .expect("write columns array config");

    let build_site = |output: PathBuf, base_path: &str| {
        let mut options = BuildOptions::new(&config, output);
        options.base_path = base_path.to_owned();
        options.cobalt = native_program("COBALT", "cobalt");
        options.pagefind = native_program("PAGEFIND", "pagefind");
        build(&options).expect("real Cobalt and Pagefind array build")
    };
    let root = build_site(temp.path().join("root-output"), "");
    let prefix = build_site(temp.path().join("prefix-output"), "/array-prefix");

    for report in [&root, &prefix] {
        for (operation_id, expected) in [
            ("min_three", json!(["string", "string", "string"])),
            ("max_sixteen", Value::Array(vec![Value::Bool(false); 16])),
            ("default_one", json!([0])),
            ("min_one", json!(["string"])),
            ("min_zero", json!([false])),
            ("max_one", json!([null])),
            ("min_two", json!(["string", "string"])),
            ("unique_false", json!([0, 0])),
            ("empty_max_zero", json!([])),
            ("empty_unbound", json!([])),
            ("empty_unique", json!([])),
            ("unique_one", json!(["string"])),
            ("referenced_items", json!(["string", "string"])),
            ("byte_limit", json!(["x".repeat(65_532)])),
            ("required_array", json!({"rows":[0,0]})),
            ("explicit_object_items", json!({})),
            ("typeless_properties_items", json!({})),
        ] {
            let html = fs::read_to_string(
                report
                    .served_dir
                    .join(format!("reference/{operation_id}/index.html")),
            )
            .expect("read generated array operation");
            let panel = example_json_panel(&html, "Example Request");
            let text = visible_text(panel.split_once('>').expect("JSON panel opening tag").1);
            let actual: Value = serde_json::from_str(text.trim())
                .unwrap_or_else(|error| panic!("parse {operation_id} JSON {text:?}: {error}"));
            assert_eq!(
                actual,
                expected,
                "{operation_id} at {}",
                report.served_dir.display()
            );
        }

        for (operation_id, pointer) in [
            (
                "unique_many",
                "#/paths/~1unique-many/post/requestBody/content/application~1json/schema/uniqueItems",
            ),
            (
                "over_limit",
                "#/paths/~1over-limit/post/requestBody/content/application~1json/schema/minItems",
            ),
            (
                "huge_bound",
                "#/paths/~1huge-bound/post/requestBody/content/application~1json/schema/minItems",
            ),
            (
                "malformed_bound",
                "#/paths/~1malformed-bound/post/requestBody/content/application~1json/schema/minItems",
            ),
            (
                "malformed_negative_bound",
                "#/paths/~1malformed-negative-bound/post/requestBody/content/application~1json/schema/minItems",
            ),
            (
                "malformed_string_bound",
                "#/paths/~1malformed-string-bound/post/requestBody/content/application~1json/schema/maxItems",
            ),
            (
                "contradictory_bounds",
                "#/paths/~1contradictory-bounds/post/requestBody/content/application~1json/schema/minItems",
            ),
            (
                "unsupported_contains",
                "#/paths/~1unsupported-contains/post/requestBody/content/application~1json/schema/contains",
            ),
            (
                "unsupported_prefix",
                "#/paths/~1unsupported-prefix/post/requestBody/content/application~1json/schema/prefixItems",
            ),
            (
                "unsupported_unevaluated",
                "#/paths/~1unsupported-unevaluated/post/requestBody/content/application~1json/schema/unevaluatedItems",
            ),
            (
                "unsupported_composition",
                "#/paths/~1unsupported-composition/post/requestBody/content/application~1json/schema/anyOf",
            ),
            (
                "unsupported_type_union",
                "#/paths/~1unsupported-type-union/post/requestBody/content/application~1json/schema/type",
            ),
            (
                "unsupported_non_string_type",
                "#/paths/~1unsupported-non-string-type/post/requestBody/content/application~1json/schema/type",
            ),
            (
                "unsupported_boolean_type",
                "#/paths/~1unsupported-boolean-type/post/requestBody/content/application~1json/schema/type",
            ),
            (
                "unsupported_null_type",
                "#/paths/~1unsupported-null-type/post/requestBody/content/application~1json/schema/type",
            ),
            (
                "malformed_type_properties",
                "#/paths/~1malformed-type-properties/post/requestBody/content/application~1json/schema/type",
            ),
            (
                "unsupported_all_of",
                "#/paths/~1unsupported-all-of/post/requestBody/content/application~1json/schema/allOf",
            ),
            (
                "unsupported_boolean_items",
                "#/paths/~1unsupported-boolean-items/post/requestBody/content/application~1json/schema/items",
            ),
            (
                "deep_array",
                "#/paths/~1deep-array/post/requestBody/content/application~1json/schema/items",
            ),
            ("recursive_items", "#/components/schemas/RecursiveItem"),
            (
                "amplified_item",
                "#/paths/~1amplified-item/post/requestBody/content/application~1json/schema/items",
            ),
            (
                "byte_over_limit",
                "#/paths/~1byte-over-limit/post/requestBody/content/application~1json/schema/items",
            ),
            (
                "byte_over_limit_escaped",
                "#/paths/~1byte-over-limit-escaped/post/requestBody/content/application~1json/schema/items",
            ),
            (
                "byte_over_limit_unicode",
                "#/paths/~1byte-over-limit-unicode/post/requestBody/content/application~1json/schema/items",
            ),
            (
                "byte_over_limit_comma",
                "#/paths/~1byte-over-limit-comma/post/requestBody/content/application~1json/schema/items",
            ),
        ] {
            let html = fs::read_to_string(
                report
                    .served_dir
                    .join(format!("reference/{operation_id}/index.html")),
            )
            .expect("read unavailable array operation");
            assert!(
                html.contains("data-example-unavailable=\"true\""),
                "{operation_id}"
            );
            assert!(
                html.contains(pointer),
                "{operation_id}: expected source pointer {pointer}"
            );
            assert!(
                !html.contains("data-code-label=\"JSON\""),
                "no partial array: {operation_id}"
            );
        }

        let provided = fs::read_to_string(
            report
                .served_dir
                .join("reference/provided_large/index.html"),
        )
        .expect("read provided large array");
        let provided_json = example_json_panel(&provided, "Example Request");
        let provided_text = visible_text(
            provided_json
                .split_once('>')
                .expect("provided JSON panel opening tag")
                .1,
        );
        let provided_value: Value =
            serde_json::from_str(provided_text.trim()).expect("provided array remains valid JSON");
        let expected_provided = Value::Array(
            (0..20)
                .map(|index| Value::String(format!("source-{index}-{}", "p".repeat(4_000))))
                .collect(),
        );
        assert_eq!(
            provided_value, expected_provided,
            "provided payload remains opaque"
        );
        assert!(
            provided_text.len() > 65_536,
            "provided array remains above derived byte cap"
        );

        let node_limit = fs::read_to_string(
            report
                .served_dir
                .join("reference/node_budget_at_limit/index.html"),
        )
        .expect("read exact node-budget array");
        let node_panel = example_json_panel(&node_limit, "Example Request");
        let node_text = visible_text(node_panel.split_once('>').expect("node JSON panel").1);
        let node_value: Value =
            serde_json::from_str(node_text.trim()).expect("node-budget JSON payload");
        assert_eq!(node_value.as_array().expect("node-budget array").len(), 7);
        assert_eq!(node_value[0].as_object().expect("item object").len(), 71);

        let response = fs::read_to_string(
            report
                .served_dir
                .join("reference/response_array/index.html"),
        )
        .expect("read response array");
        let response_json = example_json_panel(&response, "Example Response");
        assert_eq!(
            serde_json::from_str::<Value>(
                visible_text(
                    response_json
                        .split_once('>')
                        .expect("response JSON panel opening tag")
                        .1,
                )
                .trim(),
            )
            .expect("response array JSON"),
            json!([0, 0])
        );

        let directional = fs::read_to_string(
            report
                .served_dir
                .join("reference/array_directions/index.html"),
        )
        .expect("read directional array operation");
        let request = example_json_panel(&directional, "Example Request");
        let request_text = visible_text(request.split_once('>').expect("request panel").1);
        assert_eq!(
            serde_json::from_str::<Value>(request_text.trim()).expect("request array JSON"),
            json!([{"id":"string"}])
        );
        let response = example_json_panel(&directional, "Example Response");
        let response_text = visible_text(response.split_once('>').expect("response panel").1);
        assert_eq!(
            serde_json::from_str::<Value>(response_text.trim()).expect("response array JSON"),
            json!([{"id":"string","readOnly":false}])
        );

        let stylesheet = fs::read_to_string(report.served_dir.join("css/akibiyori.css"))
            .expect("read generated adapter stylesheet");
        assert!(stylesheet.contains(".example-card.response-examples > .example-card-header > .example-origin-details { position: static; }"));
        assert!(stylesheet.contains(".example-card.response-examples > .example-card-header .example-origin-popover { width: min(22rem, 100%); }"));
    }

    let repeated = build_site(temp.path().join("root-output-repeat"), "");
    for operation_id in ["min_three", "max_sixteen", "provided_large"] {
        let relative = format!("reference/{operation_id}/index.html");
        assert_eq!(
            fs::read(root.served_dir.join(&relative)).expect("first generated page bytes"),
            fs::read(repeated.served_dir.join(&relative)).expect("repeated generated page bytes"),
            "native output is deterministic for {operation_id}"
        );
    }
}

#[test]
fn native_array_bounds_follow_existing_ref_dialect_and_reject_sibling_items() {
    for (version, conflict_unavailable, sibling_items_unavailable) in
        [("3.0.3", false, false), ("3.1.1", true, true)]
    {
        let temp = TempDir::new().expect("array reference dialect temp root");
        let spec = json!({
            "openapi":version,
            "info":{"title":"Array reference dialect","version":"1"},
            "paths":{
                "/conjoined":{"post":{"operationId":"conjoined","requestBody":{"required":true,"content":{"application/json":{"schema":{"$ref":"#/components/schemas/BaseArray","maxItems":3}}}},"responses":{"204":{"description":"accepted"}}}},
                "/conflict":{"post":{"operationId":"conflict","requestBody":{"required":true,"content":{"application/json":{"schema":{"$ref":"#/components/schemas/BaseArray","maxItems":1}}}},"responses":{"204":{"description":"accepted"}}}},
                "/sibling-items":{"post":{"operationId":"sibling_items","requestBody":{"required":true,"content":{"application/json":{"schema":{"$ref":"#/components/schemas/BaseArray","items":{"type":"integer"}}}}},"responses":{"204":{"description":"accepted"}}}}
                ,"/bad-type":{"post":{"operationId":"bad_type","requestBody":{"required":true,"content":{"application/json":{"schema":{"$ref":"#/components/schemas/BaseArray","type":true,"minItems":2}}}},"responses":{"204":{"description":"accepted"}}}}
            },
            "components":{"schemas":{
                "BaseArray":{"type":"array","minItems":2,"items":{"type":"string"}}
            }}
        });
        let config = synthetic_config(
            &temp.path().join("input"),
            &spec,
            "# Reference\n",
            "/reference/",
        );
        let mut config_value: Value =
            serde_json::from_slice(&fs::read(&config).expect("read ref dialect config"))
                .expect("ref dialect config JSON");
        config_value["reference"] = json!({"layout":"columns"});
        fs::write(
            &config,
            serde_json::to_vec_pretty(&config_value).expect("serialize ref dialect config"),
        )
        .expect("write ref dialect config");

        let build_site = |output: PathBuf, base_path: &str| {
            let mut options = BuildOptions::new(&config, output);
            options.base_path = base_path.to_owned();
            options.cobalt = native_program("COBALT", "cobalt");
            options.pagefind = native_program("PAGEFIND", "pagefind");
            build(&options).expect("real schema reference array build")
        };
        for report in [
            build_site(temp.path().join("root"), ""),
            build_site(temp.path().join("prefix"), "/array-ref-prefix"),
        ] {
            for operation_id in ["conjoined", "conflict", "sibling_items", "bad_type"] {
                let html = fs::read_to_string(
                    report
                        .served_dir
                        .join(format!("reference/{operation_id}/index.html")),
                )
                .expect("read ref-bound array operation");
                if operation_id == "conflict" && conflict_unavailable {
                    assert!(html.contains("data-example-unavailable=\"true\""));
                    assert!(html.contains("#/components/schemas/BaseArray/minItems"));
                    assert!(!html.contains("data-code-label=\"JSON\""));
                } else if operation_id == "sibling_items" && sibling_items_unavailable {
                    assert!(
                        html.contains("Reference-sibling items conjunction is not synthesized.")
                    );
                    assert!(html.contains("#/paths/~1sibling-items/post/requestBody/content/application~1json/schema/items"));
                    assert!(!html.contains("data-code-label=\"JSON\""));
                } else if operation_id == "bad_type" && version == "3.1.1" {
                    assert!(html.contains("data-example-unavailable=\"true\""));
                    assert!(html.contains(
                        "#/paths/~1bad-type/post/requestBody/content/application~1json/schema/type"
                    ));
                    assert!(!html.contains("data-code-label=\"JSON\""));
                } else {
                    let panel = example_json_panel(&html, "Example Request");
                    let payload = visible_text(panel.split_once('>').expect("JSON code panel").1);
                    assert_eq!(
                        serde_json::from_str::<Value>(payload.trim()).expect("array payload JSON"),
                        json!(["string", "string"]),
                        "{version} {operation_id} at {}",
                        report.served_dir.display()
                    );
                }
            }
        }
    }
}

#[test]
fn native_invalid_array_schema_containers_keep_existing_input_errors() {
    let invalid_cases = [
        ("3.0.3", json!({"type":"array","items":[{"type":"string"}]})),
        ("3.1.1", json!({"type":"array","items":[{"type":"string"}]})),
        ("3.0.3", json!({"type":"array","items":false})),
    ];
    for (index, (version, schema)) in invalid_cases.into_iter().enumerate() {
        let temp = TempDir::new().expect("invalid array container temp root");
        let spec = json!({
            "openapi":version,
            "info":{"title":"Invalid array input","version":"1"},
            "paths":{"/invalid":{"post":{"operationId":"invalid_array","requestBody":{"required":true,"content":{"application/json":{"schema":schema}}},"responses":{"204":{"description":"accepted"}}}}},
            "components":{"schemas":{}}
        });
        let config = synthetic_config(
            &temp.path().join("input"),
            &spec,
            "# Reference\n",
            "/reference/",
        );
        let output = temp.path().join(format!("invalid-output-{index}"));
        let error = generate(&config, &output, "")
            .expect_err("invalid array schema container is rejected before sampling");
        assert!(error.to_string().contains("items"), "{error}");
        assert!(
            !output.exists(),
            "invalid schema writes no generated output"
        );
    }
}

fn example_json_panel<'a>(html: &'a str, card_label: &str) -> &'a str {
    let card = html
        .find(card_label)
        .unwrap_or_else(|| panic!("example card {card_label:?} is present"));
    let panel = html[card..]
        .find("data-code-label=\"JSON\"")
        .map(|offset| card + offset)
        .unwrap_or_else(|| panic!("JSON code panel for {card_label:?} is present"));
    let end = html[panel..]
        .find("</section>")
        .map(|offset| panel + offset)
        .unwrap_or_else(|| panic!("JSON code panel for {card_label:?} closes"));
    &html[panel..end]
}

#[test]
fn compact_operation_schema_distinguishes_ref_dialects_and_branch_only_examples() {
    for (version, has_sibling) in [("3.0.3", false), ("3.1.1", true)] {
        let temp = TempDir::new().expect("compact sibling temp root");
        let spec = json!({
            "openapi":version,
            "paths":{"/thing":{"post":{
                "operationId":"create-thing",
                "requestBody":{"required":true,"content":{"application/json":{"schema":{
                    "$ref":"#/components/schemas/Base",
                    "description":"LOCAL REF SIBLING NOTE"
                }}}},
                "responses":{"200":{"description":"ok"}}
            }}},
            "components":{"schemas":{"Base":{"type":"object","properties":{"name":{"type":"string"}}}}}
        });
        let config = synthetic_config(
            &temp.path().join("input"),
            &spec,
            "# Reference\n",
            "/reference/",
        );
        let mut config_value: Value =
            serde_json::from_slice(&fs::read(&config).expect("read config")).expect("config JSON");
        config_value["reference"] = json!({"layout":"columns"});
        fs::write(
            &config,
            serde_json::to_vec_pretty(&config_value).expect("serialize columns config"),
        )
        .expect("write columns config");
        let output = temp.path().join("generated");
        generate(&config, &output, "").expect("generate compact reference source");
        let page = generated_source(&output, "/reference/create-thing/");
        if has_sibling {
            assert!(page.contains("LOCAL REF SIBLING NOTE"), "{page}");
            assert!(
                page.contains("<figcaption>Applicable reference sibling facts"),
                "{page}"
            );
        } else {
            assert!(
                !page.contains("class=\"schema-card-description\">LOCAL REF SIBLING NOTE"),
                "{page}"
            );
            assert!(
                !page.contains("<figcaption>Applicable reference sibling facts"),
                "{page}"
            );
        }
    }

    let temp = TempDir::new().expect("branch sample temp root");
    let spec = json!({
        "openapi":"3.1.1",
        "paths":{"/thing":{"post":{
            "operationId":"create-branch",
            "requestBody":{"required":true,"content":{"application/json":{"schema":{
                "oneOf":[
                    {"type":"object","title":"Selected branch","required":["name"],"properties":{"name":{"type":"string"}}},
                    {"type":"object","title":"Unselected branch","required":["id"],"properties":{"id":{"type":"integer","minimum":5}}}
                ]
            }}}},
            "responses":{"200":{"description":"ok"}}
        }}},
        "components":{"schemas":{}}
    });
    let config = synthetic_config(
        &temp.path().join("input"),
        &spec,
        "# Reference\n",
        "/reference/",
    );
    let mut config_value: Value =
        serde_json::from_slice(&fs::read(&config).expect("read branch config"))
            .expect("config JSON");
    config_value["reference"] = json!({"layout":"columns"});
    fs::write(
        &config,
        serde_json::to_vec_pretty(&config_value).expect("serialize branch config"),
    )
    .expect("write branch config");
    let output = temp.path().join("generated");
    generate(&config, &output, "").expect("generate branch-only sample");
    let page = generated_source(&output, "/reference/create-branch/");
    assert!(
        page.contains("oneOf/0: selected oneOf alternative 1 as a reading example"),
        "{page}"
    );
    assert!(
        page.contains("&quot;name&quot;: &quot;string&quot;"),
        "{page}"
    );
    assert!(!page.contains("Example unavailable"), "{page}");

    let temp = TempDir::new().expect("dynamic compact temp root");
    let dynamic_spec = json!({
        "openapi":"3.1.1",
        "paths":{"/thing":{"post":{
            "operationId":"create-dynamic",
            "requestBody":{"required":true,"content":{"application/json":{"schema":{"$ref":"#/components/schemas/Root"}}}},
            "responses":{"200":{"description":"ok"}}
        }}},
        "components":{"schemas":{
            "Root":{"$id":"https://example.test/Root","$dynamicAnchor":"T","type":"string","required":["payload"],"properties":{"payload":{"$ref":"https://example.test/Inner"}}},
            "Inner":{"$id":"https://example.test/Inner","$defs":{"fallback":{"$dynamicAnchor":"T","type":"integer"}},"type":"object","required":["value"],"properties":{"value":{"$dynamicRef":"#T"}}}
        }}
    });
    let config = synthetic_config(
        &temp.path().join("input"),
        &dynamic_spec,
        "# Reference\n",
        "/reference/",
    );
    let mut config_value: Value =
        serde_json::from_slice(&fs::read(&config).expect("read dynamic config"))
            .expect("dynamic config JSON");
    config_value["reference"] = json!({"layout":"columns"});
    fs::write(
        &config,
        serde_json::to_vec_pretty(&config_value).expect("serialize dynamic config"),
    )
    .expect("write dynamic config");
    let output = temp.path().join("generated");
    generate(&config, &output, "").expect("generate compact dynamic resource traversal");
    let page = generated_source(&output, "/reference/create-dynamic/");
    let value_card_start = page
        .find("data-property-name=\"value\"")
        .expect("compact dynamic value row");
    let value_card = &page
        [value_card_start..page[value_card_start..].find("</section>").unwrap() + value_card_start];
    assert!(
        value_card.contains("<span class=\"property-type\">string</span>"),
        "{value_card}"
    );
    assert!(
        !value_card.contains("<span class=\"property-type\">integer</span>"),
        "{value_card}"
    );
}

#[test]
fn preflight_errors_leave_output_absent_or_unchanged() {
    let cases = [
        (
            "dialect",
            json!({"openapi":"3.2.0","paths":{},"components":{"schemas":{"Thing":{}}}}),
            "/reference/",
            "unsupported OpenAPI version",
        ),
        (
            "external",
            json!({"openapi":"3.0.0","paths":{},"components":{"schemas":{"Thing":{"$ref":"https://example.test/schema.json"}}}}),
            "/reference/",
            "external reference",
        ),
        (
            "missing",
            json!({"openapi":"3.0.0","paths":{},"components":{"schemas":{"Thing":{"$ref":"#/components/schemas/Missing"}}}}),
            "/reference/",
            "has no target",
        ),
        (
            "scalar",
            json!({"openapi":"3.0.0","paths":{},"components":{"schemas":{"Thing":"string"}}}),
            "/reference/",
            "must be an object",
        ),
        (
            "non-string-ref",
            json!({"openapi":"3.0.0","paths":{},"components":{"schemas":{"Thing":{"$ref":false}}}}),
            "/reference/",
            "$ref at #/components/schemas/Thing must be a string",
        ),
    ];
    for (name, spec, route, expected) in cases {
        let temp = TempDir::new().expect("case root");
        let input = temp.path().join("input");
        let config = synthetic_config(&input, &spec, "# Page\n", route);
        let output = temp.path().join("output");
        let error = generate(&config, &output, "").expect_err("invalid input rejected");
        assert!(error.to_string().contains(expected), "{name}: {error}");
        assert!(!output.exists(), "{name}: preflight created output");
    }

    let temp = TempDir::new().expect("frontmatter root");
    let spec = json!({"openapi":"3.0.0","paths":{},"components":{"schemas":{"Thing":{}}}});
    let config = synthetic_config(temp.path(), &spec, "---\ntitle: broken\n", "/reference/");
    let output = temp.path().join("unchanged");
    fs::create_dir(&output).expect("empty output");
    let error = generate(&config, &output, "").expect_err("unterminated frontmatter rejected");
    assert!(
        error
            .to_string()
            .contains("unterminated leading frontmatter")
    );
    assert_eq!(fs::read_dir(&output).expect("output remains").count(), 0);
}

#[test]
fn authored_document_rejects_unsafe_source_urls_before_writing() {
    let spec = json!({"openapi":"3.0.0","paths":{},"components":{"schemas":{"Thing":{}}}});
    for source_url in [
        "javascript:alert(1)",
        "https:///missing-authority",
        "https://example.test/with whitespace",
        "https://example.test\\\\path",
    ] {
        let temp = TempDir::new().expect("document source URL root");
        let config = synthetic_config(temp.path(), &spec, "A body.\n", "/reference/");
        let mut config_data: Value =
            serde_json::from_slice(&fs::read(&config).expect("read config")).expect("config JSON");
        config_data["pages"][0]["document"] = json!({
            "description":"A description",
            "source_url":source_url
        });
        fs::write(
            &config,
            serde_json::to_vec_pretty(&config_data).expect("serialize document config"),
        )
        .expect("write document config");
        let output = temp.path().join("generated");
        let error = generate(&config, &output, "").expect_err("unsafe document source URL");
        assert!(error.to_string().contains("document source_url"), "{error}");
        assert!(
            !output.exists(),
            "invalid source URL must fail before writes"
        );
    }
}

#[test]
fn brand_icon_paths_signature_and_output_collisions_fail_before_writes() {
    let spec = json!({"openapi":"3.0.0","paths":{},"components":{"schemas":{"Thing":{}}}});
    for invalid_path in ["../outside.png", "/tmp/brand.png"] {
        let temp = TempDir::new().expect("invalid brand path root");
        let config = synthetic_config(temp.path(), &spec, "# Reference\n", "/reference/");
        let mut config_value: Value =
            serde_json::from_slice(&fs::read(&config).expect("read config")).expect("config");
        config_value["brand_icon"] = json!(invalid_path);
        fs::write(
            &config,
            serde_json::to_vec_pretty(&config_value).expect("serialize config"),
        )
        .expect("write config");
        let output = temp.path().join("output");
        let error = generate(&config, &output, "").expect_err("invalid brand path rejected");
        assert!(error.to_string().contains("brand icon path"), "{error}");
        assert!(!output.exists(), "invalid brand path wrote output");
    }

    let temp = TempDir::new().expect("invalid PNG root");
    let config = synthetic_config(temp.path(), &spec, "# Reference\n", "/reference/");
    let mut config_value: Value =
        serde_json::from_slice(&fs::read(&config).expect("read config")).expect("config");
    config_value["brand_icon"] = json!("not-a-png.bin");
    fs::write(
        config.parent().expect("config root").join("not-a-png.bin"),
        b"not a PNG file",
    )
    .expect("write invalid signature input");
    fs::write(
        &config,
        serde_json::to_vec_pretty(&config_value).expect("serialize config"),
    )
    .expect("write config");
    let output = temp.path().join("invalid-png-output");
    let error = generate(&config, &output, "").expect_err("invalid PNG signature rejected");
    assert!(
        error
            .to_string()
            .contains("brand icon input must have the PNG signature")
    );
    assert!(!output.exists(), "invalid PNG wrote output");

    let missing_temp = TempDir::new().expect("missing icon root");
    let missing_config =
        synthetic_config(missing_temp.path(), &spec, "# Reference\n", "/reference/");
    let mut missing_value: Value =
        serde_json::from_slice(&fs::read(&missing_config).expect("read missing icon config"))
            .expect("config JSON");
    missing_value["brand_icon"] = json!("missing.png");
    fs::write(
        &missing_config,
        serde_json::to_vec_pretty(&missing_value).expect("serialize missing icon config"),
    )
    .expect("write missing icon config");
    let missing_output = missing_temp.path().join("missing-icon-output");
    assert!(generate(&missing_config, &missing_output, "").is_err());
    assert!(!missing_output.exists(), "missing PNG wrote output");

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().expect("symlink brand icon root");
        let config = synthetic_config(temp.path(), &spec, "# Reference\n", "/reference/");
        let outside = temp.path().join("outside.png");
        fs::write(&outside, b"not read through a symlink").expect("write outside file");
        let root = config.parent().expect("config root");
        symlink(&outside, root.join("linked.png")).expect("create icon input symlink");
        let mut config_value: Value =
            serde_json::from_slice(&fs::read(&config).expect("read config")).expect("config");
        config_value["brand_icon"] = json!("linked.png");
        fs::write(
            &config,
            serde_json::to_vec_pretty(&config_value).expect("serialize config"),
        )
        .expect("write config");
        let output = temp.path().join("symlink-output");
        let error = generate(&config, &output, "").expect_err("symlink input rejected");
        assert!(
            error
                .to_string()
                .contains("must not traverse symbolic links")
        );
        assert!(!output.exists(), "symlink brand path wrote output");
    }

    let collision_temp = TempDir::new().expect("brand target collision root");
    let config = synthetic_config(collision_temp.path(), &spec, "# Reference\n", "/reference/");
    let icon = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples/fumadocs-reference/assets/leaves-x64.png");
    let config_root = config.parent().expect("config root");
    fs::copy(&icon, config_root.join("brand.png"))
        .expect("copy actual selected PNG for collision control");
    let mut config_value: Value =
        serde_json::from_slice(&fs::read(&config).expect("read config")).expect("config");
    config_value["brand_icon"] = json!("brand.png");
    config_value["pages"]
        .as_array_mut()
        .expect("authored pages")
        .push(json!({
            "source":"page.md",
            "title":"Reserved icon route",
            "route":"/icons/brand.png/"
        }));
    fs::write(
        &config,
        serde_json::to_vec_pretty(&config_value).expect("serialize config"),
    )
    .expect("write config");
    let output = collision_temp.path().join("collision-output");
    let error = generate(&config, &output, "").expect_err("brand public target reserved");
    assert!(
        error
            .to_string()
            .contains("public file/directory collision"),
        "{error}"
    );
    assert!(
        error.to_string().contains("/icons/brand.png asset"),
        "{error}"
    );
    assert!(!output.exists(), "brand target collision wrote output");
}

#[test]
fn sidebar_groups_require_content_and_resolve_routes_before_output_writes() {
    let spec = json!({"openapi":"3.0.0","paths":{},"components":{"schemas":{"Thing":{}}}});
    let cases = [
        (
            "empty title",
            json!([{"title":"  ","links":[{"label":"Reference","href":"/reference/"}]}]),
            "sidebar group title must not be empty",
        ),
        (
            "empty links",
            json!([{"title":"Documentation","links":[]}]),
            "must contain at least one link",
        ),
        (
            "unsafe external scheme",
            json!([{"title":"Documentation","links":[{"label":"External","href":"javascript:alert(1)"}]}]),
            "http(s) URL",
        ),
        (
            "unknown internal route",
            json!([{"title":"Documentation","links":[{"label":"Missing","href":"/missing/"}]}]),
            "does not match an authored or generated route",
        ),
    ];
    for (name, groups, expected) in cases {
        let temp = TempDir::new().expect("sidebar group root");
        let config = synthetic_config(temp.path(), &spec, "# Reference\n", "/reference/");
        let mut config_data: Value =
            serde_json::from_slice(&fs::read(&config).expect("config")).expect("config JSON");
        config_data["sidebar_groups"] = groups;
        fs::write(
            &config,
            serde_json::to_vec_pretty(&config_data).expect("serialize config"),
        )
        .expect("write config");
        let output = temp.path().join("source");
        let error = generate(&config, &output, "").expect_err("invalid sidebar group");
        assert!(error.to_string().contains(expected), "{name}: {error}");
        assert!(!output.exists(), "{name}: preflight wrote output");
    }
}

#[test]
fn sidebar_sections_require_unique_internal_resolved_routes_and_known_icons() {
    let spec = json!({"openapi":"3.0.0","paths":{},"components":{"schemas":{"Thing":{}}}});
    let cases = [
        (
            "empty label",
            json!([{"label":"  ","href":"/reference/"}]),
            "label and href must not be empty",
        ),
        (
            "external route",
            json!([{"label":"External","href":"https://example.test/"}]),
            "must be an internal route",
        ),
        (
            "duplicate route",
            json!([
                {"label":"First","href":"/reference/"},
                {"label":"Second","href":"/reference/"}
            ]),
            "duplicate sidebar section route",
        ),
        (
            "unresolved route",
            json!([{"label":"Missing","href":"/missing/"}]),
            "does not match an authored or generated route",
        ),
        (
            "unknown icon",
            json!([{"label":"Reference","href":"/reference/","icon":"sparkles"}]),
            "unknown variant",
        ),
    ];
    for (name, sections, expected) in cases {
        let temp = TempDir::new().expect("sidebar section root");
        let config = synthetic_config(temp.path(), &spec, "# Reference\n", "/reference/");
        let mut config_data: Value =
            serde_json::from_slice(&fs::read(&config).expect("config")).expect("config JSON");
        config_data["sidebar_sections"] = sections;
        fs::write(
            &config,
            serde_json::to_vec_pretty(&config_data).expect("serialize config"),
        )
        .expect("write config");
        let output = temp.path().join("source");
        let error = generate(&config, &output, "").expect_err("invalid sidebar section");
        assert!(error.to_string().contains(expected), "{name}: {error}");
        assert!(!output.exists(), "{name}: invalid section wrote output");
    }
}

#[test]
fn unsafe_routes_collisions_and_nonempty_output_fail_without_writes() {
    let spec = json!({"openapi":"3.0.0","paths":{},"components":{"schemas":{"Thing":{}}}});
    for route in [
        "/../reference/",
        "/bad%2fpath/",
        "/reference/operations/",
        "/double//slash/",
    ] {
        let temp = TempDir::new().expect("route root");
        let config = synthetic_config(temp.path(), &spec, "# Page\n", route);
        let output = temp.path().join("output");
        let error = generate(&config, &output, "").expect_err("unsafe or colliding route rejected");
        assert!(error.to_string().contains("route") || error.to_string().contains("collides"));
        assert!(!output.exists());
    }

    let temp = TempDir::new().expect("output root");
    let config = synthetic_config(temp.path(), &spec, "# Page\n", "/reference/");
    let output = temp.path().join("output");
    fs::create_dir(&output).expect("existing output");
    fs::write(output.join("keep.txt"), "preserve").expect("sentinel");
    assert!(generate(&config, &output, "").is_err());
    assert_eq!(
        fs::read_to_string(output.join("keep.txt")).expect("sentinel survives"),
        "preserve"
    );
    assert!(generate(&config, &temp.path().join("other"), "/docs/%2e%2e").is_err());
}

#[test]
fn duplicate_ids_and_authored_routes_fail_during_preflight() {
    let temp = TempDir::new().expect("duplicate root");
    let spec = json!({
        "openapi":"3.0.0",
        "paths":{"/x":{"get":{"operationId":"read-x","responses":{"200":{"description":"ok"}}}}},
        "components":{"schemas":{"Thing":{}}}
    });
    let config = synthetic_config(temp.path(), &spec, "# Page\n", "/reference/");
    let mut value: Value =
        serde_json::from_slice(&fs::read(&config).expect("config")).expect("JSON");

    let first_contract = value["contracts"][0].clone();
    value["contracts"]
        .as_array_mut()
        .expect("contracts")
        .push(first_contract);
    fs::write(
        &config,
        serde_json::to_vec_pretty(&value).expect("serialize duplicate ids"),
    )
    .expect("write duplicate ids");
    let duplicate_id_output = temp.path().join("duplicate-id-output");
    let error = generate(&config, &duplicate_id_output, "").expect_err("duplicate contract id");
    assert!(error.to_string().contains("duplicate contract id"));
    assert!(!duplicate_id_output.exists());

    let config = synthetic_config(temp.path(), &spec, "# Page\n", "/reference/");
    let mut value: Value =
        serde_json::from_slice(&fs::read(&config).expect("config")).expect("JSON");
    value["contracts"][0]["id"] = json!("other");
    let first_contract = value["contracts"][0].clone();
    value["contracts"]
        .as_array_mut()
        .expect("contracts")
        .push(first_contract);
    let second = value["contracts"]
        .as_array_mut()
        .expect("contracts")
        .get_mut(1)
        .expect("second");
    second["id"] = json!("second");
    fs::write(
        &config,
        serde_json::to_vec_pretty(&value).expect("serialize duplicate op ids"),
    )
    .expect("write duplicate operation IDs");
    let duplicate_operation_output = temp.path().join("duplicate-operation-output");
    let error = generate(&config, &duplicate_operation_output, "")
        .expect_err("duplicate operationId across contracts");
    assert!(error.to_string().contains("duplicate operationId"));
    assert!(!duplicate_operation_output.exists());

    let config = synthetic_config(temp.path(), &spec, "# Page\n", "/reference/");
    let mut value: Value =
        serde_json::from_slice(&fs::read(&config).expect("config")).expect("JSON");
    let first_page = value["pages"][0].clone();
    value["pages"]
        .as_array_mut()
        .expect("pages")
        .push(first_page);
    fs::write(
        &config,
        serde_json::to_vec_pretty(&value).expect("serialize duplicate routes"),
    )
    .expect("write duplicate routes");
    let duplicate_route_output = temp.path().join("duplicate-route-output");
    let error =
        generate(&config, &duplicate_route_output, "").expect_err("duplicate authored route");
    assert!(error.to_string().contains("duplicate authored route"));
    assert!(!duplicate_route_output.exists());
}

#[test]
fn base_path_and_cli_exit_contract_are_applied() {
    let temp = TempDir::new().expect("prefix root");
    let spec = json!({
        "openapi":"3.0.0",
        "paths":{
            "/thing":{
                "get":{
                    "operationId":"read-thing",
                    "responses":{
                        "200":{
                            "description":"ok",
                            "content":{
                                "application/json":{
                                    "schema":{"$ref":"#/components/schemas/Thing"}
                                }
                            }
                        }
                    }
                }
            }
        },
        "components":{
            "schemas":{
                "Thing":{
                    "type":"object",
                    "properties":{"self":{"$ref":"#/components/schemas/Thing"}}
                }
            }
        }
    });
    let config = synthetic_config(temp.path(), &spec, "# Reference\n", "/reference/");
    let mut config_data: Value =
        serde_json::from_slice(&fs::read(&config).expect("config")).expect("config JSON");
    config_data["navigation"] = json!([
        {"label":"Reference","href":"/reference/"},
        {"label":"External","href":"https://example.test/help/"}
    ]);
    config_data["sidebar_groups"] = json!([
        {"title":"API","links":[
            {"label":"Reference","href":"/reference/"},
            {"label":"External","href":"https://example.test/help/"}
        ]}
    ]);
    config_data["sidebar_sections"] = json!([
        {"label":"Reference","href":"/reference/","icon":"book-open"}
    ]);
    fs::write(
        &config,
        serde_json::to_vec_pretty(&config_data).expect("serialize config"),
    )
    .expect("write config");
    let output = temp.path().join("prefixed-source");
    generate(&config, &output, "/preview").expect("generate with base path");
    let operation = generated_source(&output, "/reference/read-thing/");
    let model = generated_source(&output, "/reference/models/test/Thing/");
    let navigation_data: Value = serde_json::from_slice(
        &fs::read(output.join("_data/akibiyori_navigation.json")).expect("navigation data"),
    )
    .expect("navigation data JSON");
    let sidebar_data: Value = serde_json::from_slice(
        &fs::read(output.join("_data/akibiyori_sidebar.json")).expect("sidebar data"),
    )
    .expect("sidebar data JSON");
    let sections_data: Value = serde_json::from_slice(
        &fs::read(output.join("_data/akibiyori_sections.json")).expect("sections data"),
    )
    .expect("sections data JSON");
    let layout = fs::read_to_string(output.join("_layouts/default.liquid")).expect("layout");
    assert!(operation.contains("href=\"/preview/reference/models/test/Thing/\""));
    assert!(model.contains("href=\"/preview/reference/models/test/Thing/\""));
    assert_eq!(navigation_data[0]["href"], "/preview/reference/");
    assert_eq!(navigation_data[1]["href"], "https://example.test/help/");
    assert_eq!(sidebar_data[0]["title"], "API");
    assert_eq!(sidebar_data[0]["links"][0]["href"], "/preview/reference/");
    assert_eq!(
        sidebar_data[0]["links"][1]["href"],
        "https://example.test/help/"
    );
    assert_eq!(sections_data[0]["label"], "Reference");
    assert_eq!(sections_data[0]["href"], "/preview/reference/");
    assert_eq!(sections_data[0]["icon"], "book-open");
    assert_eq!(sections_data[0]["initial"], "R");
    assert!(layout.contains("/preview/css/akibiyori.css"));

    let binary = env!("CARGO_BIN_EXE_akibiyori");
    assert!(
        Command::new(binary)
            .arg("--help")
            .status()
            .expect("help")
            .success()
    );
    assert!(
        Command::new(binary)
            .arg("--version")
            .status()
            .expect("version")
            .success()
    );
    assert_eq!(
        Command::new(binary)
            .arg("--unknown")
            .status()
            .expect("usage error")
            .code(),
        Some(2)
    );
    assert_eq!(
        Command::new(binary)
            .args([
                "generate",
                "--config",
                "missing.json",
                "--output",
                "unused-output"
            ])
            .status()
            .expect("processing error")
            .code(),
        Some(1)
    );
}

#[test]
fn retained_case_collision_fails_before_output_through_cli() {
    let temp = TempDir::new().expect("collision root");
    let config = synthetic_config(
        &temp.path().join("input"),
        &retained_control("case-collision"),
        "# Reference\n",
        "/reference/",
    );
    let output = temp.path().join("source");
    let result = run_cli(&config, &output);
    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stderr).contains("portable public route collision"));
    assert!(!output.exists());
}

#[test]
fn retained_diagnostic_pointers_and_resolved_response_source_are_exact() {
    let temp = TempDir::new().expect("diagnostic root");
    let config = synthetic_config(
        &temp.path().join("input"),
        &retained_control("diagnostic-pointer"),
        "# Reference\n",
        "/reference/",
    );
    let output = temp.path().join("source");
    let result = run_cli(&config, &output);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let diagnostics: Value = serde_json::from_slice(
        &fs::read(output.join("_data/akibiyori-diagnostics.json")).expect("diagnostics"),
    )
    .expect("diagnostics JSON");
    let pointers: std::collections::BTreeSet<&str> = diagnostics
        .as_array()
        .expect("diagnostic array")
        .iter()
        .filter_map(|diagnostic| diagnostic["pointer"].as_str())
        .collect();
    for pointer in [
        "#/paths/~1x/get/parameters/0/style",
        "#/components/responses/Reply/headers",
    ] {
        assert!(
            pointers.contains(pointer),
            "missing exact source pointer {pointer}: {pointers:?}"
        );
        assert!(
            retained_control("diagnostic-pointer")
                .pointer(pointer.strip_prefix('#').expect("fragment pointer"))
                .is_some(),
            "pointer resolves against the actual source contract: {pointer}"
        );
    }
    let operation = generated_source(&output, "/reference/read-x/");
    assert!(
        operation.contains("Resolved response source at <code>#/components/responses/Reply</code>")
    );
    assert!(operation.contains("X-Value"));
    assert!(operation.contains("&quot;headers&quot;"));
}

#[test]
fn retained_hidden_identifiers_render_at_exact_public_routes_in_cobalt() {
    let temp = TempDir::new().expect("hidden identifier root");
    let config = synthetic_config(
        &temp.path().join("input"),
        &retained_control("hidden-identifiers"),
        "# Reference\n",
        "/reference/",
    );
    let mut config_value: Value =
        serde_json::from_slice(&fs::read(&config).expect("config")).expect("config JSON");
    config_value["pages"]
        .as_array_mut()
        .expect("authored pages")
        .push(json!({
            "source":"page.md","title":"Hidden guide","route":"/_guide/"
        }));
    fs::write(
        &config,
        serde_json::to_vec_pretty(&config_value).expect("serialize hidden authored route"),
    )
    .expect("write hidden authored route");
    let output = temp.path().join("source");
    let result = run_cli(&config, &output);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(
        String::from_utf8_lossy(&result.stdout)
            .contains("2 authored pages, 1 operation pages, 1 model pages")
    );
    assert!(
        generated_source_path(&output, "/reference/_read-x/")
            .expect("operation source")
            .is_file()
    );
    assert!(
        generated_source_path(&output, "/reference/models/test/_Thing/")
            .expect("model source")
            .is_file()
    );
    let guide_source_path =
        generated_source_path(&output, "/_guide/").expect("authored source map");
    assert!(guide_source_path.starts_with(output.join("pages")));
    let guide_source = fs::read_to_string(&guide_source_path).expect("authored Cobalt source");
    assert!(guide_source.contains("title: \"Hidden guide\""));
    assert!(guide_source.contains("# Reference"));
    let cobalt = Command::new("cobalt")
        .current_dir(&output)
        .args(["build", "--config", "_cobalt.yml", "--destination", "_site"])
        .output()
        .expect("actual Cobalt CLI");
    assert!(
        cobalt.status.success(),
        "{}",
        String::from_utf8_lossy(&cobalt.stderr)
    );
    assert!(output.join("_site/reference/_read-x/index.html").is_file());
    assert!(
        output
            .join("_site/reference/models/test/_Thing/index.html")
            .is_file()
    );
    let guide_html = fs::read_to_string(output.join("_site/_guide/index.html"))
        .expect("authored hidden route HTML");
    assert!(guide_html.contains("<title>Hidden guide · Synthetic contract reader</title>"));
    assert!(guide_html.contains("<h1>Reference</h1>"));
}

#[test]
fn retained_unknown_keywords_are_reported_at_each_schema_node() {
    let temp = TempDir::new().expect("unknown schema root");
    let config = synthetic_config(
        &temp.path().join("input"),
        &retained_control("leaf-unknown"),
        "# Reference\n",
        "/reference/",
    );
    let output = temp.path().join("source");
    let result = run_cli(&config, &output);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let model = generated_source(&output, "/reference/models/test/Thing/");
    assert!(model.contains("x-leaf-note") && model.contains("leaf note"));
    assert!(model.contains("&quot;not&quot;") && model.contains("&quot;integer&quot;"));
    let diagnostics: Value = serde_json::from_slice(
        &fs::read(output.join("_data/akibiyori-diagnostics.json")).expect("diagnostics"),
    )
    .expect("diagnostics JSON");
    let pointers: std::collections::BTreeSet<&str> = diagnostics
        .as_array()
        .expect("diagnostic array")
        .iter()
        .filter_map(|item| item["pointer"].as_str())
        .collect();
    assert!(pointers.contains("#/components/schemas/Thing/properties/field/x-leaf-note"));
    assert!(pointers.contains("#/components/schemas/Thing/not"));

    let branch_spec = json!({
        "openapi":"3.0.0","paths":{},"components":{"schemas":{"Branch":{
            "type":"object","allOf":[{"type":"string","title":"Branch alternative","x-branch-note":"branch note"}]
        }}}
    });
    let branch_config = synthetic_config(
        &temp.path().join("branch"),
        &branch_spec,
        "# Reference\n",
        "/reference/",
    );
    let branch_output = temp.path().join("branch-source");
    generate(&branch_config, &branch_output, "").expect("branch schema");
    let branch = generated_source(&branch_output, "/reference/models/test/Branch/");
    assert!(concise_schema_view(&branch).contains("Branch alternative"));
    let branch_diagnostics: Value = serde_json::from_slice(
        &fs::read(branch_output.join("_data/akibiyori-diagnostics.json"))
            .expect("branch diagnostics"),
    )
    .expect("branch diagnostics JSON");
    assert!(
        branch_diagnostics
            .as_array()
            .expect("array")
            .iter()
            .any(|item| item["pointer"] == "#/components/schemas/Branch/allOf/0/x-branch-note")
    );
}

#[test]
fn literal_example_ref_values_are_not_structural_references() {
    let temp = TempDir::new().expect("literal example root");
    let config = synthetic_config(
        &temp.path().join("input"),
        &retained_control("literal-example-ref"),
        "# Reference\n",
        "/reference/",
    );
    let output = temp.path().join("source");
    let result = run_cli(&config, &output);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let model = generated_source(&output, "/reference/models/test/Thing/");
    assert!(model.contains("https://example.test/literal-value"));
    assert!(!model.contains("Schema reference:"));

    let mut missing_property_ref = retained_control("literal-example-ref");
    missing_property_ref["components"]["schemas"]["Thing"]["properties"]["example"] =
        json!({"$ref":"#/components/schemas/Missing"});
    let config = synthetic_config(
        &temp.path().join("missing-property-ref"),
        &missing_property_ref,
        "# Reference\n",
        "/reference/",
    );
    let output = temp.path().join("missing-property-source");
    let result = run_cli(&config, &output);
    assert_eq!(result.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&result.stderr)
            .contains("#/components/schemas/Thing/properties/example")
    );
    assert!(!output.exists());
}

#[test]
fn reusable_parameter_aliases_resolve_with_actual_provenance_and_cycles_fail() {
    let temp = TempDir::new().expect("parameter chain root");
    let config = synthetic_config(
        &temp.path().join("input"),
        &retained_control("parameter-chain"),
        "# Reference\n",
        "/reference/",
    );
    let output = temp.path().join("source");
    let result = run_cli(&config, &output);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let operation = generated_source(&output, "/reference/read-x/");
    assert!(operation.contains("unique-query"));
    assert!(operation.contains("unique resolved fact"));
    assert!(!operation.contains("(unnamed)"));
    assert!(operation.contains("#/components/parameters/Alias → #/components/parameters/Actual"));
    let input: Value =
        serde_json::from_str(include_str!("fixtures/structural-controls.json")).expect("fixture");
    let source_spec = input["cases"]
        .as_array()
        .expect("cases")
        .iter()
        .find(|case| case["id"] == "parameter-chain")
        .expect("case")["spec"]
        .clone();
    let value: Value = serde_json::from_slice(
        &fs::read(output.join("_data/akibiyori-manifest.json")).expect("manifest"),
    )
    .expect("manifest JSON");
    let _ = value;
    let parameter = source_spec
        .pointer("/components/parameters/Actual")
        .expect("actual source target");
    assert_eq!(parameter["name"], "unique-query");

    let wrong_shape_spec = json!({
        "openapi":"3.0.0","paths":{"/x":{"get":{"operationId":"read-x","parameters":[{"$ref":"#/components/responses/NotParameter"}],"responses":{"200":{"description":"ok"}}}}},
        "components":{"responses":{"NotParameter":{"description":"not a parameter"}},"schemas":{"Thing":{}}}
    });
    let wrong_shape_config = synthetic_config(
        &temp.path().join("wrong-shape"),
        &wrong_shape_spec,
        "# Reference\n",
        "/reference/",
    );
    let wrong_shape_output = temp.path().join("wrong-shape-source");
    let error = generate(&wrong_shape_config, &wrong_shape_output, "")
        .expect_err("wrong reusable object shape fails");
    assert!(error.to_string().contains("targets an unsupported object"));
    assert!(!wrong_shape_output.exists());

    let cycle_spec = json!({
        "openapi":"3.0.0","paths":{"/x":{"get":{"operationId":"read-x","parameters":[{"$ref":"#/components/parameters/A"}],"responses":{"200":{"description":"ok"}}}}},
        "components":{"parameters":{"A":{"$ref":"#/components/parameters/B"},"B":{"$ref":"#/components/parameters/A"},"Unused":{"name":"x","in":"query","schema":{"type":"string"}}},"schemas":{"Thing":{}}}
    });
    let cycle_config = synthetic_config(
        &temp.path().join("cycle"),
        &cycle_spec,
        "# Reference\n",
        "/reference/",
    );
    let cycle_output = temp.path().join("cycle-source");
    let error =
        generate(&cycle_config, &cycle_output, "").expect_err("cyclic reusable parameters fail");
    assert!(
        error
            .to_string()
            .contains("cyclic parameters reference chain")
    );
    assert!(!cycle_output.exists());
}

#[test]
fn retained_path_item_reference_is_explicitly_unsupported_before_output() {
    let temp = TempDir::new().expect("path-item ref root");
    let config = synthetic_config(
        &temp.path().join("input"),
        &retained_control("path-item-ref"),
        "# Reference\n",
        "/reference/",
    );
    let output = temp.path().join("source");
    let result = run_cli(&config, &output);
    assert_eq!(result.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&result.stderr)
            .contains("path-item $ref is unsupported at #/paths/~1x")
    );
    assert!(!output.exists());
}

#[test]
fn native_cobalt_keeps_generated_sidebar_labels_as_literal_liquid_data() {
    let temp = TempDir::new().expect("literal sidebar Cobalt root");
    let input = temp.path().join("input");
    let spec = json!({
        "openapi": "3.0.0",
        "info": {"title": "Literal tags", "version": "1"},
        "tags": [{"name": "records", "x-displayName": "Records {{ 7 | plus: 1 }}"}],
        "paths": {
            "/records": {
                "get": {
                    "operationId": "read-records",
                    "summary": "Read {{ 8 | plus: 1 }}",
                    "tags": ["records"],
                    "responses": {"200": {"description": "ok"}}
                }
            }
        },
        "components": {"schemas": {}}
    });
    let config = synthetic_config(&input, &spec, "# Overview\n", "/reference/");
    let mut data: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    data["reference_sidebar"] = json!({"overview_label": "Scalar {{ 2 | plus: 3 }}"});
    fs::write(&config, serde_json::to_vec_pretty(&data).unwrap()).unwrap();
    let source = temp.path().join("source");
    generate(&config, &source, "").expect("generate literal sidebar source");
    let result = Command::new(native_program("COBALT", "cobalt"))
        .current_dir(&source)
        .args(["build", "--config", "_cobalt.yml", "--destination", "_site"])
        .output()
        .expect("run native Cobalt with generated navigation");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let html = fs::read_to_string(source.join("_site/reference/index.html"))
        .expect("Cobalt generated reference navigation");
    assert!(html.contains("Scalar {{ 2 | plus: 3 }}"));
    assert!(html.contains("Records {{ 7 | plus: 1 }}"));
    assert!(html.contains("Read {{ 8 | plus: 1 }}"));
    assert!(!html.contains("Scalar 5"));
    assert!(!html.contains("Records 8"));
    assert!(!html.contains("Read 9"));
}

#[test]
fn cobalt_renders_escaped_contract_text_and_preserves_literal_liquid() {
    let version = Command::new("cobalt")
        .arg("--version")
        .output()
        .expect("installed Cobalt required by make check");
    assert!(version.status.success());
    let temp = TempDir::new().expect("Cobalt root");
    let input = temp.path().join("input");
    let spec = json!({
        "openapi":"3.0.0",
        "paths":{"/unsafe":{"get":{"operationId":"read-unsafe","summary":"\"<script>alert('x')</script>","responses":{"200":{"description":"ok"}}}}},
        "components":{"schemas":{"Thing":{"type":"object","description":"<img src=x onerror=alert(1)>","properties":{"value":{"type":"string","description":"<script>field()</script> & \"quoted\""}}}}}
    });
    let config = synthetic_config(
        &input,
        &spec,
        "# Page\n\nLiteral Liquid: `{{ 4 | plus: 1 }}` and `{% assign x = 2 %}`\n",
        "/reference/",
    );
    let mut config_data: Value =
        serde_json::from_slice(&fs::read(&config).expect("read config")).expect("config JSON");
    config_data["title"] = json!("\"<script>site()</script>");
    config_data["pages"][0]["title"] = json!("\"<script>page()</script>");
    config_data["navigation"] = json!([
        {"label":"{{ 4 | plus: 1 }}","href":"/reference/"},
        {"label":"{% assign x = 2 %}","href":"/reference/"},
        {"label":"<script>nav()</script> & \"quoted\"","href":"/reference/"}
    ]);
    config_data["sidebar_groups"] = json!([
        {"title":"Guides {{ 7 | plus: 1 }}","links":[
            {"label":"{{ 7 | plus: 1 }}","href":"/reference/"},
            {"label":"{% if %}","href":"/reference/"},
            {"label":"<script>nav()</script> & \"quoted\"","href":"/reference/"}
        ]}
    ]);
    fs::write(
        &config,
        serde_json::to_vec_pretty(&config_data).expect("serialize hostile config"),
    )
    .expect("write hostile config");
    let output = temp.path().join("source");
    generate(&config, &output, "").expect("generate");
    let result = Command::new("cobalt")
        .current_dir(&output)
        .args(["build", "--config", "_cobalt.yml", "--destination", "_site"])
        .output()
        .expect("run native Cobalt");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let html = fs::read_to_string(output.join("_site/reference/models/test/Thing/index.html"))
        .expect("rendered model HTML");
    assert!(html.contains("&lt;script&gt;field()&lt;/script&gt;"));
    let reference = fs::read_to_string(output.join("_site/reference/index.html"))
        .expect("authored reference HTML");
    assert!(
        reference.contains("{{ 4 | plus: 1 }}"),
        "literal output: {reference}"
    );
    assert!(
        reference.contains("{% assign x = 2 %}"),
        "literal output: {reference}"
    );
    assert!(reference.contains("Guides {{ 7 | plus: 1 }}"));
    assert!(reference.contains("{% if %}"));
    assert!(reference.contains("&lt;script&gt;nav()&lt;/script&gt; &amp; &quot;quoted&quot;"));
    assert!(!reference.contains("Guides 8"));
    assert!(!reference.contains("Literal Liquid: <code>5</code>"));
    assert!(html.contains("&lt;img src=x onerror=alert(1)&gt;"));
    assert!(!html.contains("<img src=x onerror=alert(1)>"));
    let operation = fs::read_to_string(output.join("_site/reference/read-unsafe/index.html"))
        .expect("operation HTML");
    assert!(operation.contains("&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt;"));
    assert!(!operation.contains("<script>alert('x')</script>"));
    assert!(html.contains("&lt;img src=x onerror=alert(1)&gt;"));
    assert!(!html.contains("<img src=x onerror=alert(1)>"));
    let title = reference
        .lines()
        .find(|line| line.contains("<title>"))
        .expect("title line");
    assert!(
        title.contains("&lt;script&gt;page()&lt;/script&gt;"),
        "{title}"
    );
    assert!(
        title.contains("&lt;script&gt;site()&lt;/script&gt;"),
        "{title}"
    );
}

fn showcase_manifest_with_absolute_configs(root: &Path, path: &Path) -> Value {
    let mut manifest: Value = serde_json::from_slice(
        &fs::read(root.join("akibiyori-showcase.json")).expect("read showcase manifest"),
    )
    .expect("parse showcase manifest");
    // Keep this navigation-only fixture focused on legacy owner/category behavior.
    let manifest_object = manifest.as_object_mut().expect("showcase object");
    manifest_object.remove("theme");
    manifest_object.remove("theme_scope");
    for site in manifest["sites"].as_array_mut().expect("sites array") {
        let config = site["config"].as_str().expect("config path");
        site["config"] = json!(root.join(config).display().to_string());
    }
    fs::write(
        path,
        serde_json::to_vec_pretty(&manifest).expect("serialize test manifest"),
    )
    .expect("write test manifest");
    manifest
}

#[test]
fn showcase_context_is_opt_in_public_only_and_composes_global_urls() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let config = root.join("akibiyori-docs.json");
    let manifest = root.join("akibiyori-showcase.json");
    let temp = TempDir::new().expect("temporary showcase generation");
    let output = temp.path().join("showcase");
    let options = ShowcaseOptions {
        manifest,
        site: "docs".to_owned(),
    };

    generate_with_showcase(&config, &output, "/preview", &options)
        .expect("generate Docs with showcase context");
    let projection: Value = serde_json::from_slice(
        &fs::read(output.join("_data/akibiyori_showcase.json")).expect("showcase data"),
    )
    .expect("parse showcase projection");
    assert_eq!(projection["docs"]["href"], "/preview/docs/");
    assert_eq!(
        projection["categories"][0]["href"],
        "/preview/demos/openapi/"
    );
    assert_eq!(projection["current_label"], "Akibiyori Docs");
    let sites = projection["sites"].as_array().expect("API sites");
    assert_eq!(sites.len(), 4);
    assert_eq!(sites[1]["href"], "/preview/demos/planets/reference/");
    assert!(sites.iter().all(|site| site.get("config").is_none()));
    let serialized = serde_json::to_string(&projection).unwrap();
    assert!(!serialized.contains(&root.display().to_string()));
    assert!(!serialized.contains("akibiyori-showcase.json"));

    let legacy_output = temp.path().join("without-context");
    generate(&config, &legacy_output, "/preview").expect("legacy generation remains available");
    assert!(!legacy_output.join("_data/akibiyori_showcase.json").exists());
}

#[test]
fn showcase_validation_rejects_wrong_owner_before_output_writes() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let config = root.join("akibiyori-docs.json");
    let temp = TempDir::new().expect("temporary invalid showcase");
    let manifest_path = temp.path().join("showcase.json");
    let mut manifest = showcase_manifest_with_absolute_configs(root, &manifest_path);
    manifest["categories"][0]["site"] = json!("planets");
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();

    let output = temp.path().join("must-remain-absent");
    let options = ShowcaseOptions {
        manifest: manifest_path,
        site: "docs".to_owned(),
    };
    let error = generate_with_showcase(&config, &output, "", &options)
        .expect_err("category route belongs to Docs, not the existing Planets site");
    assert!(
        error
            .to_string()
            .contains("not authored by its named owner")
    );
    assert!(
        !output.exists(),
        "owner failure happens before output writes"
    );
}

#[test]
fn showcase_manifest_rejects_invalid_graphs_without_mutating_outputs() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let config = root.join("akibiyori-docs.json");
    let temp = TempDir::new().expect("temporary invalid manifests");

    fn unknown_field(value: &mut Value) {
        value["unexpected"] = json!(true);
    }
    fn wrong_version(value: &mut Value) {
        value["version"] = json!(2);
    }
    fn duplicate_site(value: &mut Value) {
        value["sites"][1]["id"] = value["sites"][0]["id"].clone();
    }
    fn duplicate_mount(value: &mut Value) {
        value["sites"][1]["mount"] = value["sites"][0]["mount"].clone();
    }
    fn unknown_category(value: &mut Value) {
        value["sites"][1]["category"] = json!("missing");
    }
    fn empty_categories(value: &mut Value) {
        value["categories"] = json!([]);
    }
    fn control_label(value: &mut Value) {
        value["sites"][1]["label"] = json!("bad\nlabel");
    }
    fn unused_category(value: &mut Value) {
        for site in value["sites"].as_array_mut().unwrap().iter_mut().skip(1) {
            site.as_object_mut().unwrap().remove("category");
        }
    }
    fn missing_required_docs_site(value: &mut Value) {
        value["docs"].as_object_mut().unwrap().remove("site");
    }
    fn null_required_docs(value: &mut Value) {
        value["docs"] = Value::Null;
    }
    fn unchanged(_: &mut Value) {}

    struct InvalidCase {
        name: &'static str,
        mutate: fn(&mut Value),
        current_site: &'static str,
    }
    let cases = [
        InvalidCase {
            name: "unknown-field",
            mutate: unknown_field,
            current_site: "docs",
        },
        InvalidCase {
            name: "wrong-version",
            mutate: wrong_version,
            current_site: "docs",
        },
        InvalidCase {
            name: "duplicate-site",
            mutate: duplicate_site,
            current_site: "docs",
        },
        InvalidCase {
            name: "duplicate-mount",
            mutate: duplicate_mount,
            current_site: "docs",
        },
        InvalidCase {
            name: "unknown-category",
            mutate: unknown_category,
            current_site: "docs",
        },
        InvalidCase {
            name: "empty-categories",
            mutate: empty_categories,
            current_site: "docs",
        },
        InvalidCase {
            name: "control-label",
            mutate: control_label,
            current_site: "docs",
        },
        InvalidCase {
            name: "unused-category",
            mutate: unused_category,
            current_site: "docs",
        },
        InvalidCase {
            name: "missing-required-docs-site",
            mutate: missing_required_docs_site,
            current_site: "docs",
        },
        InvalidCase {
            name: "null-required-docs",
            mutate: null_required_docs,
            current_site: "docs",
        },
        InvalidCase {
            name: "unknown-current-site",
            mutate: unchanged,
            current_site: "missing",
        },
    ];
    for case in cases {
        let manifest_path = temp.path().join(format!("{}.json", case.name));
        let mut manifest = showcase_manifest_with_absolute_configs(root, &manifest_path);
        (case.mutate)(&mut manifest);
        fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        let output = temp.path().join(format!("{}-output", case.name));
        let options = ShowcaseOptions {
            manifest: manifest_path,
            site: case.current_site.to_owned(),
        };
        assert!(
            generate_with_showcase(&config, &output, "", &options).is_err(),
            "invalid manifest case {} must fail",
            case.name
        );
        assert!(
            !output.exists(),
            "{} failure leaves absent output unchanged",
            case.name
        );
    }

    let manifest_path = temp.path().join("invalid-empty-output.json");
    let mut manifest = showcase_manifest_with_absolute_configs(root, &manifest_path);
    manifest["categories"] = json!([]);
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let output = temp.path().join("preexisting-empty-output");
    fs::create_dir(&output).unwrap();
    let options = ShowcaseOptions {
        manifest: manifest_path,
        site: "docs".to_owned(),
    };
    assert!(generate_with_showcase(&config, &output, "", &options).is_err());
    assert_eq!(fs::read_dir(&output).unwrap().count(), 0);
}

#[test]
fn showcase_accepts_optional_category_and_same_config_at_distinct_mounts() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let config = root.join("akibiyori-docs.json");
    let temp = TempDir::new().expect("temporary valid manifest variants");
    let manifest_path = temp.path().join("valid-variants.json");
    let mut manifest = showcase_manifest_with_absolute_configs(root, &manifest_path);
    manifest["sites"][1]["category"] = Value::Null;
    manifest["sites"][2]
        .as_object_mut()
        .unwrap()
        .remove("category");
    let mut planets_copy = manifest["sites"][2].clone();
    planets_copy["id"] = json!("planets-copy");
    planets_copy["label"] = json!("Planet API copy");
    planets_copy["mount"] = json!("/demos/planets-copy");
    planets_copy["category"] = json!("openapi");
    manifest["sites"].as_array_mut().unwrap().push(planets_copy);
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();

    let output = temp.path().join("valid-output");
    let options = ShowcaseOptions {
        manifest: manifest_path,
        site: "docs".to_owned(),
    };
    generate_with_showcase(&config, &output, "/preview", &options)
        .expect("optional category values and reused config at a distinct mount are valid");
    let data: Value =
        serde_json::from_slice(&fs::read(output.join("_data/akibiyori_showcase.json")).unwrap())
            .unwrap();
    assert_eq!(data["sites"].as_array().unwrap().len(), 3);
    assert!(data["sites"].as_array().unwrap().iter().any(|site| {
        site["id"] == "planets-copy" && site["href"] == "/preview/demos/planets-copy/reference/"
    }));
}

#[test]
fn native_showcase_without_section_counterparts_falls_back_to_owned_entry() {
    let temp = TempDir::new().expect("temporary no-section showcase");
    let input = temp.path().join("input");
    let config = synthetic_config(
        &input,
        &json!({"openapi":"3.0.0","paths":{},"components":{"schemas":{}}}),
        "# Shared overview\n",
        "/reference/",
    );
    let manifest_path = temp.path().join("showcase.json");
    let manifest = json!({
        "version":1,
        "docs":{"site":"docs","route":"/reference/","label":"Documentation"},
        "categories":[{"id":"api","label":"API","site":"docs","route":"/reference/"}],
        "sites":[
            {"id":"docs","label":"Docs","config":config,"mount":"","entry_route":"/reference/"},
            {"id":"demo","label":"Demo","config":config,"mount":"/demo","entry_route":"/reference/","category":"api"}
        ]
    });
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();

    for (base_path, name) in [("/demo", "root"), ("/wayfinding-prefix/demo", "prefix")] {
        let output = temp.path().join(name);
        let mut options = BuildOptions::new(&config, &output);
        options.base_path = base_path.to_owned();
        options.cobalt = native_program("COBALT", "cobalt");
        options.pagefind = native_program("PAGEFIND", "pagefind");
        let report = akibiyori::build_with_showcase(
            &options,
            &ShowcaseOptions {
                manifest: manifest_path.clone(),
                site: "demo".to_owned(),
            },
        )
        .expect("actual no-section showcase Cobalt and Pagefind build");
        let projection: Value = serde_json::from_slice(
            &fs::read(report.source_dir.join("_data/akibiyori_showcase.json")).unwrap(),
        )
        .unwrap();
        assert!(projection["sites"][0].get("documentation_href").is_none());
        assert!(projection["sites"][0].get("reference_href").is_none());
        assert_eq!(
            projection["sites"][0]["href"],
            format!("{base_path}/reference/")
        );
        let html = fs::read_to_string(report.served_dir.join("reference/index.html"))
            .expect("read actual no-section showcase overview");
        assert!(html.contains(&format!(
            "data-showcase-site href=\"{base_path}/reference/\" aria-current=\"true\">Demo</a>"
        )));
    }
}

#[test]
fn legacy_build_options_literal_and_cli_showcase_pair_remain_supported() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let options = BuildOptions {
        config: root.join("akibiyori-docs.json"),
        output: root.join("target/s3-compatibility-never-built"),
        base_path: String::new(),
        cobalt: native_program("COBALT", "cobalt"),
        pagefind: native_program("PAGEFIND", "pagefind"),
    };
    let _ = options;

    let temp = TempDir::new().expect("temporary CLI outputs");
    let output = temp.path().join("paired");
    let library_output = temp.path().join("library");
    let library_options = ShowcaseOptions {
        manifest: root.join("akibiyori-showcase.json"),
        site: "docs".to_owned(),
    };
    generate_with_showcase(
        &root.join("akibiyori-docs.json"),
        &library_output,
        "",
        &library_options,
    )
    .expect("direct library projection succeeds");
    let result = Command::new(env!("CARGO_BIN_EXE_akibiyori"))
        .args([
            "generate",
            "--config",
            root.join("akibiyori-docs.json").to_str().unwrap(),
            "--output",
            output.to_str().unwrap(),
            "--showcase-manifest",
            root.join("akibiyori-showcase.json").to_str().unwrap(),
            "--showcase-site",
            "docs",
        ])
        .current_dir(root)
        .output()
        .expect("run actual paired CLI");
    assert!(
        result.status.success(),
        "paired CLI succeeds: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let cli_projection: Value = serde_json::from_slice(
        &fs::read(output.join("_data/akibiyori_showcase.json")).expect("read CLI projection"),
    )
    .expect("CLI projection is JSON");
    let library_projection: Value = serde_json::from_slice(
        &fs::read(library_output.join("_data/akibiyori_showcase.json"))
            .expect("read library projection"),
    )
    .expect("library projection is JSON");
    assert_eq!(cli_projection, library_projection);

    let invalid_output = temp.path().join("unpaired");
    let result = Command::new(env!("CARGO_BIN_EXE_akibiyori"))
        .args([
            "generate",
            "--config",
            root.join("akibiyori-docs.json").to_str().unwrap(),
            "--output",
            invalid_output.to_str().unwrap(),
            "--showcase-manifest",
            root.join("akibiyori-showcase.json").to_str().unwrap(),
        ])
        .current_dir(root)
        .output()
        .expect("run actual unpaired CLI");
    assert!(!result.status.success());
    assert!(!invalid_output.exists());
}

#[cfg(unix)]
#[test]
fn showcase_owner_compares_canonical_config_and_provided_root() {
    use std::os::unix::fs::symlink;

    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let temp = TempDir::new().expect("temporary config aliases");
    let alias_root = temp.path().join("file-alias");
    fs::create_dir(&alias_root).unwrap();
    let docs_alias = alias_root.join("akibiyori-docs.json");
    symlink(root.join("akibiyori-docs.json"), &docs_alias).unwrap();

    let manifest_path = temp.path().join("file-alias-manifest.json");
    let mut manifest = showcase_manifest_with_absolute_configs(root, &manifest_path);
    manifest["sites"][0]["config"] = json!(docs_alias.display().to_string());
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();

    let options = ShowcaseOptions {
        manifest: manifest_path,
        site: "docs".to_owned(),
    };
    let output = temp.path().join("file-alias-output");
    let error = generate_with_showcase(&root.join("akibiyori-docs.json"), &output, "", &options)
        .expect_err("same canonical file with a different provided-input root is rejected");
    assert!(error.to_string().contains("config file and input root"));
    assert!(!output.exists());

    let planets_config = root.join("examples/planets.json");
    let wrong_current_output = temp.path().join("wrong-current-owner");
    let error = generate_with_showcase(
        &planets_config,
        &wrong_current_output,
        "/demos/planets",
        &options,
    )
    .expect_err("the selected current owner must match the provided config");
    assert!(error.to_string().contains("config file and input root"));
    assert!(!wrong_current_output.exists());

    let planets_manifest = temp.path().join("planets-manifest.json");
    showcase_manifest_with_absolute_configs(root, &planets_manifest);
    let planets_options = ShowcaseOptions {
        manifest: planets_manifest,
        site: "planets".to_owned(),
    };
    let wrong_base_output = temp.path().join("wrong-base");
    let error = generate_with_showcase(
        &planets_config,
        &wrong_base_output,
        "/unrelated",
        &planets_options,
    )
    .expect_err("the current base must end in the selected owner's mount");
    assert!(error.to_string().contains("exact suffix"));
    assert!(!wrong_base_output.exists());

    let directory_alias = temp.path().join("directory-alias");
    symlink(root, &directory_alias).unwrap();
    let aliased_manifest = directory_alias.join("akibiyori-showcase.json");
    let accepted_output = temp.path().join("directory-alias-output");
    let options = ShowcaseOptions {
        manifest: aliased_manifest,
        site: "docs".to_owned(),
    };
    generate_with_showcase(
        &directory_alias.join("akibiyori-docs.json"),
        &accepted_output,
        "",
        &options,
    )
    .expect("directory symlink and relative manifest paths preserve the same canonical root");
}

#[test]
fn native_source_details_keep_pointer_identity_and_control_safe_copy_values() {
    fn decode_attribute_entities(value: &str) -> String {
        value
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&")
    }

    fn source_reference_carriers(html: &str) -> Vec<String> {
        let attribute = "data-source-reference-literal=\"";
        let mut remaining = html;
        let mut carriers = Vec::new();
        while let Some(start) = remaining.find(attribute) {
            let value = &remaining[start + attribute.len()..];
            let end = value.find('"').expect("closed generated carrier attribute");
            let carrier = decode_attribute_entities(&value[..end]);
            assert!(
                !carrier.chars().any(|character| character <= '\u{001f}'),
                "HTML carrier contains only JSON escapes for C0 values"
            );
            carriers.push(carrier);
            remaining = &value[end + 1..];
        }
        carriers
    }

    fn source_json_code<'a>(html: &'a str, caption: &str) -> &'a str {
        let figure_start = format!(
            "<figure class=\"source-code-block\" data-source-code-block><figcaption>{caption} "
        );
        let figure = html
            .split_once(&figure_start)
            .expect("caption identifies a source JSON figure")
            .1;
        let code = figure
            .split_once("</figcaption><pre tabindex=\"0\"><code>")
            .expect("source JSON figure has code")
            .1;
        code.split_once("</code></pre>")
            .expect("source JSON figure code closes")
            .0
    }

    let temp = TempDir::new().expect("source details native root");
    let control_name = "line\r\nnul\0";
    let control_reference_name = "control-ref\r\nnul\0";
    let spec = json!({
        "openapi": "3.1.1",
        "info": {"title": "Source locations", "version": "1"},
        "paths": {
            "/source": {
                "parameters": [{"name": "shared", "in": "query", "schema": {"type": "string"}}],
                "get": {"operationId": "inspect-source-details", "responses": {"200": {"description": "Other method"}}},
                "x-path-item-extension": {"retained": true},
                "post": {
                    "operationId": "create-source-details",
                    "parameters": [{"$ref": "#/components/parameters/Trace"}],
                    "requestBody": {
                        "required": true,
                        "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Root"}}}
                    },
                    "responses": {"200": {"$ref": "#/components/responses/Created"}}
                }
            }
        },
        "components": {
            "parameters": {"Trace": {"name": "x-trace", "in": "header", "schema": {"type": "string"}}},
            "responses": {"Created": {"description": "Created", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Root"}}}}},
            "schemas": {
                "Root": {
                    "type": "object",
                    "properties": {
                        "slash/key": {"type": "object", "properties": {"leaf": {"type": "string"}}},
                        "tilde~key": {"type": "object", "properties": {"leaf": {"type": "string"}}},
                        "%2F": {"type": "object", "properties": {"leaf": {"type": "string"}}},
                        "~1": {"type": "object", "properties": {"leaf": {"type": "string"}}},
                        "": {"type": "object", "properties": {"leaf": {"type": "string"}}},
                        "0": {"type": "object", "properties": {"leaf": {"type": "string"}}},
                        "quote\"<&{{liquid}}🙂": {"type": "object", "properties": {"leaf": {"type": "string"}}},
                        "referenced": {"$ref": "#/components/schemas/Leaf", "description": "3.1 local annotation"},
                        (control_name): {"type": "object", "properties": {"value": {"type": "string"}}},
                        (control_reference_name): {"$ref": "#/components/schemas/Scalar", "description": "control sibling annotation"}
                    }
                },
                "Leaf": {"type": "object", "properties": {"leaf": {"type": "integer"}}},
                "Scalar": {"type": "string"}
            }
        }
    });
    let config = synthetic_config(
        &temp.path().join("input"),
        &spec,
        "# Reference\n",
        "/reference/",
    );
    let mut config_value: Value =
        serde_json::from_slice(&fs::read(&config).expect("config")).expect("config JSON");
    config_value["reference"] = json!({"layout": "columns"});
    fs::write(
        &config,
        serde_json::to_vec_pretty(&config_value).expect("serialize config"),
    )
    .expect("write columns config");

    let mut root_options = BuildOptions::new(&config, temp.path().join("root-build"));
    root_options.cobalt = native_program("COBALT", "cobalt");
    root_options.pagefind = native_program("PAGEFIND", "pagefind");
    let root = build(&root_options).expect("actual root Cobalt/Pagefind source-details build");
    let mut prefix_options = BuildOptions::new(&config, temp.path().join("prefix-build"));
    prefix_options.base_path = "/source-details".to_owned();
    prefix_options.cobalt = native_program("COBALT", "cobalt");
    prefix_options.pagefind = native_program("PAGEFIND", "pagefind");
    let prefix =
        build(&prefix_options).expect("actual prefix Cobalt/Pagefind source-details build");

    let relative = Path::new("reference/create-source-details/index.html");
    for report in [&root, &prefix] {
        let page =
            fs::read_to_string(report.served_dir.join(relative)).expect("native operation HTML");
        assert!(page.contains("<h2>Operation source</h2>"));
        assert!(page.contains("<summary>View OpenAPI definition</summary>"));
        assert!(page.contains("<figcaption>Operation JSON "));
        assert!(page.contains("<summary>Containing path item</summary>"));
        assert!(page.contains("<figcaption>Containing path item JSON "));
        assert!(page.contains("<summary>Parameter schema source</summary>"));
        assert!(page.contains("<summary>Parameter definition</summary>"));
        assert!(page.contains("<summary>Response schema source</summary>"));
        assert!(page.contains("<summary>Response definition</summary>"));
        assert!(page.contains("<summary>Request schema source</summary>"));
        assert_eq!(page.matches("<dt>Contract ID</dt>").count(), 1);
        assert!(page.contains("<figcaption>Schema JSON"));
        assert!(page.contains("<figcaption>Reference object JSON"));
        assert!(page.contains("<figcaption>Applicable reference sibling facts"));
        let root_schema_json = serde_json::to_string_pretty(&spec["components"]["schemas"]["Root"])
            .expect("serialize original terminal schema");
        assert!(page.contains(&escape_html_for_test(&root_schema_json)));
        let reference_object_json =
            serde_json::to_string_pretty(&json!({"$ref":"#/components/schemas/Root"}))
                .expect("serialize original reference object");
        assert!(page.contains(&escape_html_for_test(&reference_object_json)));
        let operation_json = serde_json::to_string_pretty(&spec["paths"]["/source"]["post"])
            .expect("serialize exact operation object");
        let path_item_json = serde_json::to_string_pretty(&spec["paths"]["/source"])
            .expect("serialize exact containing path item");
        let encoded_operation = escape_html_for_test(&operation_json);
        let encoded_path_item = escape_html_for_test(&path_item_json);
        let operation_source_start = page
            .find("<details class=\"operation-source\"")
            .expect("operation source disclosure");
        let path_item_source_start = page
            .find("<details class=\"operation-path-item-source\"")
            .expect("the path item has its own advanced source disclosure");
        assert!(operation_source_start < path_item_source_start);
        let operation_panel = &page[operation_source_start..path_item_source_start];
        assert!(operation_panel.contains("<figcaption>Operation JSON "));
        assert_eq!(
            source_json_code(operation_panel, "Operation JSON"),
            encoded_operation
        );
        assert!(!operation_panel.contains("</details>"));
        let path_item_panel = &page[path_item_source_start..];
        assert!(path_item_panel.contains("<dt>Path item JSON pointer</dt>"));
        assert!(path_item_panel.contains("Containing path item reference"));
        assert!(path_item_panel.contains("&quot;get&quot;"));
        assert!(path_item_panel.contains("&quot;shared&quot;"));
        assert_eq!(
            source_json_code(path_item_panel, "Containing path item JSON"),
            encoded_path_item
        );
        assert!(path_item_panel.contains("x-path-item-extension"));
        assert!(page.contains("3.1 local annotation"));
        assert!(page.contains("document[&quot;components&quot;][&quot;schemas&quot;][&quot;Root&quot;][&quot;properties&quot;][&quot;slash/key&quot;]"));
        assert!(page.contains("document[&quot;components&quot;][&quot;schemas&quot;][&quot;Root&quot;][&quot;properties&quot;][&quot;tilde~key&quot;]"));
        assert!(page.contains("%2F"), "percent escapes remain literal");
        assert!(
            page.contains("[&quot;~1&quot;]"),
            "~01 decodes to the literal key ~1"
        );
        assert!(page.contains("[&quot;&quot;]"), "empty tokens are retained");
        assert!(
            page.contains("[&quot;0&quot;]"),
            "numeric tokens remain quoted keys"
        );
        assert!(page.contains("liquid}}"), "Liquid-looking text is data");
        assert!(!page.contains("class=\"schema-original\""));
        assert!(!page.contains("class=\"schema-source-summary\""));
        assert_eq!(
            page.matches("<details class=\"schema-source-details\"")
                .count(),
            page.matches("<section class=\"schema-card").count(),
            "every compact schema card owns exactly one source-details disclosure"
        );

        let expected_raw_pointer = format!("#/components/schemas/Root/properties/{control_name}");
        assert!(
            spec.pointer(&expected_raw_pointer[1..]).is_some(),
            "the canonical C0 pointer resolves against the real contract"
        );
        assert!(page.contains("JSON pointer (JSON string)"));
        let carrier = source_reference_carriers(&page)
            .into_iter()
            .map(|value| {
                serde_json::from_str::<String>(&value).expect("JSON source reference carrier")
            })
            .find(|value| value.contains(&expected_raw_pointer))
            .expect("control-containing source pointer carrier");
        assert_eq!(carrier, format!("spec.json{expected_raw_pointer}"));
        let encoded_display = serde_json::to_string(&carrier).expect("display JSON string");
        let visible_reference = escape_html_for_test(&encoded_display);
        assert!(page.contains("Source reference (JSON string)"));
        assert!(page.contains(&visible_reference));
        let defined_in_display = serde_json::to_string(&expected_raw_pointer)
            .expect("defined-in JSON-string pointer display");
        assert!(page.contains(&escape_html_for_test(&defined_in_display)));
        assert!(page.contains("Source pointer (JSON string)"));
    }

    let root_page =
        fs::read_to_string(root.served_dir.join(relative)).expect("root operation HTML");
    let prefix_page =
        fs::read_to_string(prefix.served_dir.join(relative)).expect("prefix operation HTML");
    assert!(root_page.contains("href=\"/reference/models/test/Root/"));
    assert!(prefix_page.contains("href=\"/source-details/reference/models/test/Root/"));
    assert!(
        root.served_dir
            .join("pagefind/pagefind-entry.json")
            .is_file()
    );
    assert!(
        prefix
            .served_dir
            .join("pagefind/pagefind-entry.json")
            .is_file()
    );
}

fn escape_html_for_test(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[test]
fn native_array_reference_owns_its_schema_details_in_both_dialects() {
    fn property_section<'a>(html: &'a str, property_name: &str) -> &'a str {
        let marker = format!("data-property-name=\"{property_name}\"");
        let marker_at = html.find(&marker).expect("array property owner exists");
        let start = html[..marker_at]
            .rfind("<section class=\"property-card\"")
            .expect("array property section start");
        let mut cursor = start;
        let mut depth = 0usize;
        loop {
            let remaining = &html[cursor..];
            let next_open = remaining.find("<section");
            let next_close = remaining.find("</section>");
            match (next_open, next_close) {
                (_, None) => panic!("unclosed property section"),
                (Some(open), Some(close)) if open < close => {
                    depth += 1;
                    cursor += open + "<section".len();
                }
                (_, Some(close)) => {
                    depth -= 1;
                    cursor += close + "</section>".len();
                    if depth == 0 {
                        return &html[start..cursor];
                    }
                }
            }
        }
    }

    fn array_source_drawer(property: &str) -> &str {
        let marker = "data-array-property-source";
        let marker_at = property
            .find(marker)
            .expect("array-property source owner marker");
        let start = property[..marker_at]
            .rfind("<details")
            .expect("owned drawer start");
        let mut cursor = start;
        let mut depth = 0usize;
        loop {
            let remaining = &property[cursor..];
            let next_open = remaining.find("<details");
            let next_close = remaining.find("</details>");
            match (next_open, next_close) {
                (_, None) => panic!("unclosed owned source drawer"),
                (Some(open), Some(close)) if open < close => {
                    depth += 1;
                    cursor += open + "<details".len();
                }
                (_, Some(close)) => {
                    depth -= 1;
                    cursor += close + "</details>".len();
                    if depth == 0 {
                        return &property[start..cursor];
                    }
                }
            }
        }
    }

    let rows_schema = json!({
        "type": "array",
        "items": {"type": "object", "properties": {"name": {"type": "string"}}}
    });
    for (version, dialect) in [("3.0.3", "3.0"), ("3.1.1", "3.1")] {
        let temp = TempDir::new().expect("array source-details root");
        let spec = json!({
            "openapi": version,
            "info": {"title": "Array source ownership", "version": "1"},
            "paths": {
                "/records": {
                    "post": {
                        "operationId": "create-records",
                        "requestBody": {
                            "required": true,
                            "content": {"application/json": {"schema": {
                                "type": "object",
                                "properties": {
                                    "rows": {
                                        "$ref": "#/components/schemas/Rows",
                                        "description": "Array reference annotation"
                                    }
                                }
                            }}}
                        },
                        "responses": {"204": {"description": "Created"}}
                    }
                }
            },
            "components": {"schemas": {"Rows": rows_schema}}
        });
        let config = synthetic_config(
            &temp.path().join("input"),
            &spec,
            "# Reference\n",
            "/reference/",
        );
        let mut config_value: Value =
            serde_json::from_slice(&fs::read(&config).expect("config")).expect("config JSON");
        config_value["reference"] = json!({"layout": "columns"});
        fs::write(
            &config,
            serde_json::to_vec_pretty(&config_value).expect("serialize columns config"),
        )
        .expect("write columns config");

        let mut outputs = Vec::new();
        for (name, base_path) in [("root", ""), ("prefix", "/source-details")] {
            let mut options = BuildOptions::new(&config, temp.path().join(format!("{name}-build")));
            options.base_path = base_path.to_owned();
            options.cobalt = native_program("COBALT", "cobalt");
            options.pagefind = native_program("PAGEFIND", "pagefind");
            let report = build(&options).expect("real root/prefix Cobalt and Pagefind build");
            let page = fs::read_to_string(
                report
                    .served_dir
                    .join("reference/create-records/index.html"),
            )
            .expect("array operation HTML");
            let property = property_section(&page, "rows");
            assert_eq!(
                property.matches("data-array-property-source").count(),
                1,
                "one property-owned drawer for {dialect} {name}"
            );
            assert_eq!(
                property
                    .matches("<details class=\"schema-source-details\"")
                    .count(),
                2,
                "the array property and its item schema have separate owners"
            );
            assert!(property.contains("#/components/schemas/Rows/items"));
            assert!(property.contains("#/components/schemas/Rows"));
            let drawer = array_source_drawer(property);
            let terminal_json = serde_json::to_string_pretty(&rows_schema)
                .expect("serialize referenced array schema");
            assert!(drawer.contains(&escape_html_for_test(&terminal_json)));
            assert!(drawer.contains("Referenced from"));
            assert!(drawer.contains("/properties/rows"));
            assert!(drawer.contains("Array reference annotation"));
            if dialect == "3.0" {
                assert!(drawer.contains("OpenAPI 3.0 reference siblings"));
                assert!(!drawer.contains("Applicable reference sibling facts"));
            } else {
                assert!(drawer.contains("Applicable reference sibling facts"));
            }
            outputs.push((base_path, report.served_dir));
        }
        for (base_path, output) in outputs {
            let page = fs::read_to_string(output.join("reference/create-records/index.html"))
                .expect("built array HTML");
            let expected = format!("{base_path}/reference/models/test/Rows/");
            assert!(page.contains(&expected), "owning model target {expected}");
            assert!(output.join("pagefind/pagefind-entry.json").is_file());
        }
    }
}

#[test]
fn real_demo_configs_generate_complete_contract_accordion_memberships_at_root_and_prefix() {
    struct ExpectedGroup {
        title: &'static str,
        links: &'static [(&'static str, &'static str)],
    }

    const PLANETS: &[ExpectedGroup] = &[
        ExpectedGroup {
            title: "Planets",
            links: &[
                ("getAllData", "GET"),
                ("createPlanet", "POST"),
                ("getPlanet", "GET"),
                ("deletePlanet", "DELETE"),
                ("updatePlanet", "PUT"),
                ("uploadImage", "POST"),
                ("webhook-newPlanet-post", "webhook"),
            ],
        },
        ExpectedGroup {
            title: "Celestial Bodies",
            links: &[("createCelestialBody", "POST")],
        },
        ExpectedGroup {
            title: "Authentication",
            links: &[
                ("createUser", "POST"),
                ("getToken", "POST"),
                ("getMe", "GET"),
            ],
        },
    ];
    const KUBERNETES: &[ExpectedGroup] = &[ExpectedGroup {
        title: "apiextensions_v1",
        links: &[
            ("getApiextensionsV1APIResources", "GET"),
            ("listApiextensionsV1CustomResourceDefinition", "GET"),
            ("createApiextensionsV1CustomResourceDefinition", "POST"),
            (
                "deleteApiextensionsV1CollectionCustomResourceDefinition",
                "DELETE",
            ),
            ("readApiextensionsV1CustomResourceDefinition", "GET"),
            ("patchApiextensionsV1CustomResourceDefinition", "PATCH"),
            ("deleteApiextensionsV1CustomResourceDefinition", "DELETE"),
            ("replaceApiextensionsV1CustomResourceDefinition", "PUT"),
            ("readApiextensionsV1CustomResourceDefinitionStatus", "GET"),
            (
                "patchApiextensionsV1CustomResourceDefinitionStatus",
                "PATCH",
            ),
            (
                "replaceApiextensionsV1CustomResourceDefinitionStatus",
                "PUT",
            ),
            ("watchApiextensionsV1CustomResourceDefinitionList", "GET"),
            ("watchApiextensionsV1CustomResourceDefinition", "GET"),
        ],
    }];
    const PETSTORE: &[ExpectedGroup] = &[
        ExpectedGroup {
            title: "pet",
            links: &[
                ("addPet", "POST"),
                ("updatePet", "PUT"),
                ("findPetsByStatus", "GET"),
                ("findPetsByTags", "GET"),
                ("getPetById", "GET"),
                ("updatePetWithForm", "POST"),
                ("deletePet", "DELETE"),
                ("uploadFile", "POST"),
            ],
        },
        ExpectedGroup {
            title: "store",
            links: &[
                ("getInventory", "GET"),
                ("placeOrder", "POST"),
                ("getOrderById", "GET"),
                ("deleteOrder", "DELETE"),
            ],
        },
        ExpectedGroup {
            title: "user",
            links: &[
                ("createUser", "POST"),
                ("createUsersWithListInput", "POST"),
                ("loginUser", "GET"),
                ("logoutUser", "GET"),
                ("getUserByName", "GET"),
                ("deleteUser", "DELETE"),
                ("updateUser", "PUT"),
            ],
        },
    ];
    const OBSERVATORY: &[ExpectedGroup] = &[ExpectedGroup {
        title: "Catalog operations",
        links: &[("read-observation", "GET"), ("list-instruments", "GET")],
    }];

    let configurations: &[(&str, &str, &str, &[ExpectedGroup])] = &[
        (
            "examples/planets.json",
            "Scalar Galaxy API",
            "Overview",
            PLANETS,
        ),
        (
            "examples/planets-light.json",
            "Scalar Galaxy API",
            "Overview",
            PLANETS,
        ),
        (
            "examples/planets-system.json",
            "Scalar Galaxy API",
            "Overview",
            PLANETS,
        ),
        (
            "examples/kubernetes/config.json",
            "Kubernetes API Extensions",
            "Overview",
            KUBERNETES,
        ),
        (
            "examples/petstore/config.json",
            "Swagger Petstore",
            "Overview",
            PETSTORE,
        ),
        (
            "examples/observatory/config.json",
            "Catalog contract",
            "Overview",
            OBSERVATORY,
        ),
        (
            "examples/observatory/config-theme.json",
            "Catalog contract",
            "Catalog API reference",
            OBSERVATORY,
        ),
        (
            "examples/observatory/config-theme-builtin.json",
            "Catalog contract",
            "Catalog API reference",
            OBSERVATORY,
        ),
        (
            "examples/observatory/config-theme-pair.json",
            "Catalog contract",
            "Catalog API reference",
            OBSERVATORY,
        ),
        (
            "examples/observatory/config-theme-demo.json",
            "Catalog contract",
            "Catalog API reference",
            OBSERVATORY,
        ),
    ];
    let source_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let temp = TempDir::new().expect("real demo configuration outputs");

    for (config_relative, contract_title, overview_label, expected_groups) in configurations {
        for (mount, suffix) in [("", "root"), ("/accordion-prefix", "prefix")] {
            let config = source_root.join(config_relative);
            let output = temp.path().join(format!(
                "{}-{suffix}",
                config_relative.replace(['/', '.'], "-")
            ));
            generate(&config, &output, mount)
                .unwrap_or_else(|error| panic!("generate {config_relative} at {mount}: {error}"));

            let sidebar: Value = serde_json::from_slice(
                &fs::read(output.join("_data/akibiyori_reference_sidebar.json"))
                    .expect("generated contract-accordion data"),
            )
            .expect("valid generated sidebar JSON");
            assert_eq!(
                sidebar["overview"]["label"], *overview_label,
                "{config_relative} overview label"
            );
            assert_eq!(
                sidebar["overview"]["href"],
                format!("{mount}/reference/"),
                "{config_relative} overview route"
            );
            assert_eq!(
                sidebar["groups"],
                json!([]),
                "{config_relative} legacy groups"
            );
            let contracts = sidebar["contracts"]
                .as_array()
                .expect("contract accordion projection");
            assert_eq!(contracts.len(), 1, "{config_relative} contract count");
            let contract = &contracts[0];
            assert_eq!(
                contract["title"], *contract_title,
                "{config_relative} title"
            );
            let groups = contract["groups"].as_array().expect("tag groups");
            assert_eq!(
                groups.len(),
                expected_groups.len(),
                "{config_relative} group count"
            );

            for (group, expected_group) in groups.iter().zip(*expected_groups) {
                assert_eq!(
                    group["title"], expected_group.title,
                    "{config_relative} group"
                );
                let links = group["links"].as_array().expect("operation links");
                assert_eq!(
                    links.len(),
                    expected_group.links.len(),
                    "{config_relative} / {} membership",
                    expected_group.title
                );
                for (link, (operation_id, badge)) in links.iter().zip(expected_group.links) {
                    assert_eq!(
                        link["href"],
                        format!("{mount}/reference/{operation_id}/"),
                        "{config_relative} operation route"
                    );
                    if *badge == "webhook" {
                        assert_eq!(link["badge"]["kind"], "webhook", "{operation_id} badge");
                    } else {
                        assert_eq!(link["badge"]["kind"], "method", "{operation_id} badge kind");
                        assert_eq!(
                            link["badge"]["value"], *badge,
                            "{operation_id} method badge"
                        );
                    }
                }
            }
        }
    }
}
