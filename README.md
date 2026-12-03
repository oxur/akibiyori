# Akibiyori

[![][build-badge]][build]
[![][crate-badge]][crate]
[![][tag-badge]][tag]
[![][docs-badge]][docs]

[![][logo]][logo-large]

Akibiyori is a reusable Rust library and command line tool that turns supplied OpenAPI 3.0.x, 3.1.0 or 3.1.1 JSON or supported YAML contracts plus authored Markdown into Cobalt source pages and static sites. It is a structural documentation reader, not an OpenAPI validator or a business-payload generator. The [project docs and native demo hub](docs/index.md) are built from this checkout.

## Use the CLI

Akibiyori 0.1.0-rc1 is a pre-release candidate for crates.io. Check that exact version's current registry listing before using the registry install command; otherwise install from a source checkout or extracted archive. See [Install](docs/install.md), [Dependencies and support](docs/dependencies.md), and [Releasing](docs/releasing.md). The repository and badge links below use the project's intended GitHub location.

To use Akibiyori as a site author, start with the [consumer installation guide](docs/install.md), then follow the [consumer quick start](docs/quickstart.md) with the complete neutral site in `examples/starter-site/`. Contributors can use the repository's Make recipes below.

```sh
akibiyori generate --config site.json --output cobalt-source [--base-path /docs]
akibiyori build --config site.json --output build-root [--base-path /docs] \
  [--cobalt /path/to/cobalt] [--pagefind /path/to/pagefind]
akibiyori serve --config site.json --output target/preview [--base-path /docs] \
  [--assets assets] [--host 127.0.0.1] [--port 8000]
akibiyori build-showcase --manifest showcase.json --output target/showcase
akibiyori serve-showcase --manifest showcase.json --output target/showcase-preview
```

A configuration contains version `1`, a site title, contract identifiers and relative JSON or supported JSON-compatible YAML paths, authored Markdown paths/titles/routes, and navigation links. An optional `sidebar_groups` list supplies grouped links for the reference shell; when omitted, existing navigation is shown in one Documentation group. An authored page may opt into a document header with `document: { "description": "...", "source_url": "https://..." }`. With `document`, the config page title is rendered as the header h1, so the body should not repeat it. Without `document`, the title is metadata only and the authored Markdown body supplies its own visible heading. Description is plain text, and a source URL must be an absolute HTTP(S) URL with a non-empty authority and no whitespace, control characters or backslashes. The page shows a direct source link and a Copy Markdown action containing the title, description and authored Markdown. Pages without `document` keep their authored body and breadcrumb behavior. Unknown fields and versions fail. Routes preserve logical spelling and case; generated pages use mapped `index.html` targets, including dotted identifiers. Output paths are checked against generated CSS, JavaScript, font, icon and Pagefind assets. Local references resolve against resources declared in the supplied input; logical document identifiers do not authorize network fetching. Unresolved or unsupported reference forms fail before output. Literal example/default/extension JSON remains data. Reusable parameter, request-body and response aliases are resolved with cycle checks and source pointers. Path Item Object `$ref` expansion is unsupported and fails before output. Caller titles, content, contracts, labels and links remain caller-owned data.

## Library

```rust
akibiyori::generate(config_path, output, base_path)
akibiyori::build(&BuildOptions::new(config_path, output))
```

`generate` returns a `GenerationReport` with authored, operation and model page counts plus presentation diagnostics. Inputs, route/reference validation and rendering finish before the first output write. Output must be absent or an empty real directory. A write-time filesystem failure can leave partial output.

`build` writes `build-root/source/` and `build-root/site/`, then builds and indexes the served site. Cargo builds use the pinned Cobalt 0.20.4 and Pagefind 1.5.2 libraries by default, so site authors do not need those executables on `PATH`. With `--base-path /docs`, it indexes only the served `site/docs/` subtree and applies the prefix once to generated links. Supplying `--cobalt` or `--pagefind` selects that external executable for the named engine; paths with directory components resolve from the caller's working directory and bare names resolve through `PATH`.

`serve` performs that real build, serves the selected site locally, and watches the declared runtime inputs. Complete successful builds replace the served tree; later invalid edits report an error while the last successful tree remains available. Its output is a preview-managed root: a later serve may reuse a matching root owned by the same config and base path, while an unrelated existing root is refused; ordinary static builds still require an absent or empty output. The preview binds the output to its OS-resolved physical path before creating ownership state, so parent-directory segments are interpreted after any symlink in the path. The optional `--assets DIR` binds one dedicated physical directory resolved from the caller's working directory, merges noncolliding files into served `assets/`, and does not add those downloads to the search index. If an asset-path ancestor is retargeted to a different physical directory while previewing, the preview reports a build failure and keeps the last good site until the original path is restored; stop and restart to select a different assets directory. `--no-watch` still performs the initial build and serves it. Use the printed Ready URL when selecting a custom host or port. Installed CLI previews watch authored runtime inputs only. The repository Make preview targets also run a contributor supervisor: it watches the finite Rust renderer and embedded `src/`/`theme/` inputs, rebuilds the real CLI with Cargo, and switches the stable front address only after a replacement reports Ready. Failed compilation or startup keeps the last good preview. The helper itself is not self-rebuilding; restart the Make command after editing `tools/preview/`. It uses separate development caches and output roots and is excluded from published packages. The default `live-preview` feature adds tiny_http 0.12.0, notify 9.0.0, ctrlc 3.5.0 and mime_guess 2.0.5. An active response may delay cancellation until its peer reads or disconnects.

`build-showcase` runs the ordinary build pipeline once for every owner in the version-1 manifest, keeps a separate source tree and Pagefind index for each owner, validates the combined file namespace, and writes the merged site to `showcase-root/site/`. Its `--base-path` is shared by every member. `--showcase-expected-sites` can require an exact comma-separated owner set. `serve-showcase` uses the same composition for each preview generation, watches the manifest and every current owner's declared config, contracts, pages, icons and theme inputs, and publishes only complete generations. Its Ready URL uses the manifest's Docs owner route. Whole-showcase serving does not accept `--assets`; use the member's supported brand icon, icon pack or theme asset declarations when those fit, and use standalone `serve --assets` for a separate project preview. The same manifest and base path can be reused after a member or Docs owner changes.

The older `--showcase-manifest` plus `--showcase-site` pair on `generate`, `build` and `serve` remains the selected-member API: it projects shared navigation/theme context while producing only one site's output. Use `build-showcase` or `serve-showcase` when you want the entire manifest assembled.

An empty `BuildOptions.cobalt` or `BuildOptions.pagefind` selects the bundled library when the default `bundled-build` feature is enabled. Nonempty fields preserve the existing `PathBuf` API and explicitly select external tools. Without default features, empty fields select `cobalt` and `pagefind` on `PATH`. Explicit external versions and the fresh/empty output-root state are checked before source generation. Later engine failures can leave partial output; inspect it before removal. The build never deletes caller output and reports the failing stage in typed errors. The registered 0.1.0-rc1 package remains the earlier external-tools candidate; bundled engines are unreleased next-candidate behavior.

Generated `/search/` uses the bundled Pagefind UI with a small local adapter. Article/reference content is indexed while site chrome and the search page are excluded. Schema fields have stable fragment IDs, allowing field-level search results. Operation/model indexes remain available without JavaScript. The reference-first shell has grouped navigation, a right contents rail, breadcrumbs, a skip link, keyboard-visible focus, bounded reading width and local overflow for long tables and code; no blanket accessibility-conformance claim is made.

Cobalt processes Liquid before Markdown. Generated and copied authored Markdown has complete frontmatter with `templated: false`; a complete leading authored frontmatter block is stripped, and an unterminated block fails. The caller owns the authored content and navigation data.

## Example

`examples/observatory/` is an independently authored illustrative catalog with two operations, nine named models and three Markdown pages. Its guide follows the observation response envelope through a selected variant, shared fields, an instrument and a calibration timestamp. The names and values are examples and make no claim about a live service.

`examples/petstore/` retains a pinned, unchanged public OpenAPI 3.0.4 Petstore contract with its Apache License 2.0 text and source provenance. Its guide follows `getPetById` into the `Pet` schema and searchable fields, with limits on non-JSON examples made explicit. It is a static reader example; no Petstore endpoint or authentication flow is executed.

`examples/fumadocs-reference.json` and `examples/fumadocs-reference/` provide a separate public specimen with adapted Quick Start and framework introduction prose, rich ordinary Markdown/HTML examples, and the Observatory contract as input. The upstream prose, compiled styles, fonts, icon and licenses are credited in `THIRD_PARTY_NOTICES.md` and `theme/vendor/PROVENANCE.md`. The Planets example renders a separately identified four-reference derivative of a pinned Scalar OpenAPI 3.1.1 document; the original source and TypeScript example remain unchanged for provenance.

## Theme modes

Sites can use the bundled Fumadocs or generic neutral-example theme, or provide a local version-1 role manifest and trusted CSS/assets. Deploy presentation is the default: authors choose a Dark and Light profile and a site-level Dark, Light or System preference. Demo presentation is opt-in and exposes every catalog profile in the native Theme control. Use `--theme-mode demo` or `--theme-mode deploy` with `generate`, `build` or `serve` to override the configured presentation. The first-party five-site hub declares its catalog and `theme_scope` once in `akibiyori-showcase.json`, so one Theme choice follows readers across its Docs and API pages at root or prefix. See the [theme authoring guide](docs/themes.md) and [reader design system](theme/DESIGN_SYSTEM.md).

## Development

Rust 1.95 is the exercised toolchain and declared `rust-version`; no lower MSRV is claimed. The lockfile is committed. The default features link Cobalt, Pagefind, a Tokio runtime and the local-preview server/watcher dependencies; the public build and preview APIs are synchronous and do not change the caller's runtime. The package has no Node, npm, Go, plugin framework or runtime network lookup.

- Ordinary Cargo-built site builds use bundled engines and need no separate Cobalt, Pagefind or ImageMagick executable. The full contributor `make check` also runs explicit-tool compatibility tests with real Cobalt 0.20.4 and Pagefind 1.5.2; optional icon regeneration uses ImageMagick 7's `magick` command (see [icon tooling](docs/icons.md)). To install the compatibility tools from their pinned Rust crates:

  ```sh
  cargo install cobalt-bin --version 0.20.4 --locked
  cargo install pagefind --version 1.5.2 --locked
  ```

- `make compile` checks the Rust package and creates the initial lockfile if needed.
- `make check` runs formatting, locked check/clippy, docs and tests using the bundled engines by default; tests for explicit executable behavior use the actual Cobalt and Pagefind tools. Set `COBALT` and `PAGEFIND` to executable paths to select external tools.
- The package consumer builds and serves a two-owner showcase from an extracted archive, then checks no-default, bundled-only and live-only feature selections against that same archive. CI enables `TEST_OUTPUT=--nocapture` on `make check` to retain that package receipt without repeating the package test.
- `make check` and `make test` use one libtest thread per test binary by default, so independent native-preview tests do not compete for host watcher resources. Concurrency inside each test remains unchanged; set `TEST_THREADS` on the make command to exercise aggregate test concurrency. The default suite exercises real preview watcher batches, rebuilds and recovery through the service. Direct five-second native child-callback delivery is host-dependent and remains an opt-in diagnostic, not a product guarantee. Run both raw-callback diagnostics with `cargo test --locked --lib native_callback_diagnostic_ -- --ignored --nocapture`.
- The pre-index generated-source follow-up scenario is also an opt-in host-timed diagnostic: its writer must observe generated phase A before the initial site index exists. The elevated `make check` run did not observe that window, so it made no phase-B edit and did not verify the follow-up assertions. Run it explicitly with `cargo test --locked --test serve generated_source_edit_before_initial_site_index_is_followed_up_without_another_write -- --ignored --nocapture` when the host can arrange that phase window.
- `make example` builds the root example under `target/example/observatory-build/{source,site}`.
- `make example-prefix` builds it beneath `/akibiyori-test` under `target/example/observatory-prefix-build/{source,site/akibiyori-test}`.
- `make reference-example` builds the separate specimen under `target/example/fumadocs-reference-build/{source,site}`.
- `make reference-example-prefix` builds it beneath `/fumadocs-reference` under `target/example/fumadocs-reference-prefix-build/{source,site/fumadocs-reference}`.
- `make petstore-example` builds the pinned Petstore fixture under `target/example/petstore-build/{source,site}`; `make petstore-example-prefix` builds it beneath `/petstore-reference` under `target/example/petstore-prefix-build/{source,site/petstore-reference}`.
- `make docs` and `make docs-prefix` build the project guide independently. `make demo-site` and `make demo-site-prefix` assemble those docs with the Observatory, Planets, Kubernetes, and Petstore sites while keeping their Pagefind indexes separate.
- `make serve-demo-site` and `make serve-demo-site-prefix` run the same five-owner composition as a real watched local preview; the Ready URL points to the manifest's Docs owner route.
- Example recipes remove prior output only when an adjacent ownership marker exists and the output is still a real directory. Direct CLI failures can leave partial output without a marker; the managed demo-site recipe discards its failed private candidate and keeps any prior marked output.
- `make clean-example` removes only marked example outputs.

The Pagefind 1.5.2 UI, CSS, JavaScript runtime and WASM data are generated from served pages by the bundled library or an explicitly selected executable. `theme/js/akibiyori-mode.js`, `theme/js/akibiyori-search.js` and `theme/js/akibiyori-reading.js` are the handwritten browser adapters maintained with the generated output contract. The mode adapter reads the site's scoped visitor preference and current System color preference, updates the effective Light/Dark root mode, and synchronizes the native select on persisted page restoration. Search is local to the generated index and makes no API calls. The bounded asset inventory is not a vulnerability-free or zero-JavaScript claim.

## Scope limits

All named component schemas receive pages, but this renderer does not claim full OpenAPI conformance or complete interpretation of every extension, callback, encoding, discriminator or JSON Schema dialect feature. Unsupported schema keywords receive diagnostics with source pointers and remain visible in retained JSON. Unsupported operation features similarly receive diagnostics and retained source details. Contract examples are labeled and are not asserted valid. Root and prefixed demo builds are framework examples, not production site integration, comprehensive accessibility certification or full framework parity.

[//]: ---Named-Links---

[logo]: assets/images/v1-banner-y250.png
[logo-large]: assets/images/v1-banner.png
[build]: https://github.com/oxur/akibiyori/actions/workflows/ci.yml
[build-badge]: https://github.com/oxur/akibiyori/actions/workflows/ci.yml/badge.svg
[crate]: https://crates.io/crates/akibiyori
[crate-badge]: https://img.shields.io/crates/v/akibiyori.svg
[docs]: https://docs.rs/akibiyori/
[docs-badge]: https://img.shields.io/badge/rust-documentation-blue.svg
[tag-badge]: https://img.shields.io/github/tag/oxur/akibiyori.svg
[tag]: https://github.com/oxur/akibiyori/tags

See [the favicon and home-screen icon pack](docs/icons.md) for local icon generation, optional configuration, and shared head tags.
