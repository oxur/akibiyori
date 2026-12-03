# Changelog

## Unreleased — next candidate (not in registry 0.1.0-rc1)

- Repository Make preview targets now rebuild the real Akibiyori CLI after Rust renderer or embedded theme changes and preserve one front URL while a ready replacement starts. Installed CLI previews continue to watch authored runtime inputs only; the contributor supervisor is excluded from published packages.

- Upgrade the live-preview watcher to notify 9.0.0 to avoid its previous macOS FSEvents shutdown purge and improve stream stop behavior while retaining the native backend.
- Update `url` to 2.5.9 to address RUSTSEC-2026-0592; Cargo resolves the required `form_urlencoded` 1.2.3 dependency.
- Update the transitive `pin-project-lite` lock entry to 0.2.19, the current unyanked release, so the extracted package's offline consumer lockfile generation can resolve.

### Added

- Default Cargo builds use pinned Cobalt and Pagefind Rust libraries, so complete site builds do not require separately installed executables.
- External executable paths remain explicit overrides; disabling default features restores `cobalt` and `pagefind` PATH selection.
- The synchronous library build supports callers that already have a Tokio runtime by running Pagefind in an owned worker thread and runtime.
- The default `live-preview` feature adds `akibiyori serve` for one project's real build pipeline, local HTTP preview and watched authored inputs.
- Added whole-manifest `build-showcase` and `serve-showcase` commands and the `build_showcase`/`ServeOptions::for_showcase` library APIs. Each owner keeps its own build source and Pagefind index; the builder validates and merges one composed site, and the preview watches current owner inputs while retaining the last complete generation after errors.
- Successful preview builds replace the served site as a complete generation; later invalid inputs keep the last successful site available for repair.
- An optional preview asset directory can stage author-owned files without indexing arbitrary downloads.
- Added `make serve-demo-site` and `make serve-demo-site-prefix` for root and `/akibiyori-docs` all-owner previews.
- The extracted-package consumer now builds a whole showcase through the public Rust API and serves, edits, recovers and stops it through the installed CLI. It also checks the same archive with the supported nondefault feature selections.

### Updated

- Documented the new optional engine dependencies and their effect on the default Rust dependency graph.
- Kept generation-only use independent of the bundled build engines.
- Added `make serve-docs` and `make serve-docs-prefix` local workflows while retaining static build targets.
- Updated the static demo-site wrapper to invoke the whole-showcase builder once and stage same-filesystem candidates before replacing a marked output.

This next-candidate behavior is present only in this source tree. The published 0.1.0-rc1 package remains unchanged and still requires the native executables for site builds; it does not provide `serve`.

## 0.1.0-rc1 — Pre-release (2026-11-13)

### Added

- A reusable Rust library and `akibiyori` command-line tool for generating Cobalt source and building static sites from supported OpenAPI contracts and authored Markdown.
- A shared documentation and API-reference reader with generated operation/model pages, local search, progressive examples and navigation, and named theme demo/deploy pairs.
- Public Observatory, Scalar Galaxy, Kubernetes API Extensions and Swagger Petstore examples, plus a complete neutral consumer starter with an OpenAPI contract, Markdown and author-owned image/CSV assets.
- A pinned macOS and Linux CI matrix with native root/prefix site builds, repository checks, package-consumer verification and a separate RustSec audit.
- A consumer-facing dependency and support guide covering host limits, native tools, browser notices and the maintainer refresh process.
- Compile-time emission of first-party and third-party license notices into each generated Cobalt source tree under `licenses/akibiyori/`.

### Updated

- Updated the pinned Ammonia dependency to 4.2.5 for its upstream SVG/MathML mutation-XSS fix.
- Retained the Pagefind 1.5.2 and selected browser-component license texts with public source provenance.

### Support limits

The reader is not a full OpenAPI validator and does not implement every schema dialect or extension. Example contracts remain bounded reading examples, not proof of complete conformance. Cobalt 0.20.4 and Pagefind 1.5.2 are separately installed native tools; author-owned assets require explicit staging. The configured 0.1.0-rc1 CI targets macOS and Linux; Windows is outside the tested host matrix.

### Release status

This pre-release does not stand in for stable 0.1.0. Check crates.io for this exact version before using registry installation; this changelog does not assert registry availability or hosted CI completion. Stable release steps remain separate.
