use std::fs;
use std::path::PathBuf;

use akibiyori::{GenerationOptions, ShowcaseBuildOptions, build_showcase};
use serde_json::json;
use tempfile::TempDir;

fn repository_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn generic_manifest(path: &std::path::Path) {
    let root = repository_root();
    let manifest = json!({
        "version": 1,
        "docs": {"site": "docs", "route": "/docs/", "label": "Manual"},
        "categories": [
            {"id": "demos", "label": "Demonstrations", "site": "demo", "route": "/"}
        ],
        "sites": [
            {
                "id": "demo",
                "label": "Demo API",
                "config": root.join("examples/observatory/config.json"),
                "mount": "/api",
                "entry_route": "/reference/",
                "category": "demos"
            },
            {
                "id": "docs",
                "label": "Documentation",
                "config": root.join("akibiyori-docs.json"),
                "mount": "/manual",
                "entry_route": "/docs/"
            }
        ]
    });
    fs::write(
        path,
        serde_json::to_vec_pretty(&manifest).expect("serialize manifest"),
    )
    .expect("write manifest");
}

#[test]
fn generic_showcase_build_composes_demo_before_docs_under_shared_prefix() {
    let temp = TempDir::new().expect("temporary build root");
    let manifest = temp.path().join("showcase.json");
    let output = temp.path().join("build");
    generic_manifest(&manifest);

    let generation = GenerationOptions::default()
        .with_showcase_expected_sites(vec!["demo".into(), "docs".into()]);
    let options = ShowcaseBuildOptions::new(&manifest, &output)
        .with_base_path("/preview")
        .with_generation_options(generation);
    let report = build_showcase(&options).expect("build every real showcase member");

    assert_eq!(
        report
            .sites
            .iter()
            .map(|site| site.id.as_str())
            .collect::<Vec<_>>(),
        ["demo", "docs"]
    );
    assert_eq!(report.entry_route, "/manual/docs/");
    assert_eq!(report.served_dir, output.join("site/preview"));
    assert!(report.served_dir.join("api/reference/index.html").is_file());
    assert!(report.served_dir.join("manual/docs/index.html").is_file());
    assert!(
        report.sites[0]
            .build
            .source_dir
            .join("_data/akibiyori_showcase.json")
            .is_file()
    );
    assert!(
        report.sites[1]
            .build
            .source_dir
            .join("_data/akibiyori_showcase.json")
            .is_file()
    );
}
