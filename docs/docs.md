# Akibiyori Docs

These pages help site authors install Akibiyori, build a complete starter and maintain their own site. Start with [Install](install/) and the consumer [Quick start](quickstart/). Contributors can use the repository examples and Make recipes below.

## Build and learn

- [Install](install/) Akibiyori from a local package and Rust; Cobalt and Pagefind are optional external-tool overrides for ordinary builds.
- [Quick start](quickstart/) builds the starter site outside the checkout, then shows contributor docs and example recipes.
- [Author Markdown](authoring/) explains authored pages, route-relative links and generated frontmatter.
- [Configure a site](configuration/) covers strict JSON configuration and the optional reference-reader settings.
- [Build and maintain](maintenance/) describes repeatable native builds and output ownership.
- [Package checks](releasing/) explains the local package checks and labels the future registry command as untested.

## Design the reader

- [Design guidelines](design/) introduces the current reading principles, colour and state roles, typography, layout, and shared specimens.

## Understand the reader

- [Theme authoring](themes/) documents the built-in and local theme contracts.
- [Reference reader](reference-reader/) describes supported contract reading, examples and limits.
- [Public fixture provenance and bounds](public-fixtures/) records the separate public inputs and their measured limits.
- [Third-party notices](credits/) identifies adapted material and retained licenses.

## Keep the examples distinct

The [demo hub](../demos/) assembles four separate public inputs. The Observatory contract is a tutorial for the generated reader; it is not an API reference for Akibiyori's Rust library or command line. The Scalar Galaxy API and its separately credited upstream Fumadocs prose are different destinations. Each demo keeps its own generated routes and search index, and none of the examples is contacted as a live service.

## Preview these project docs

From the repository root, this target runs the contributor supervisor: it watches the Rust renderer and embedded theme inputs, invokes Cargo to rebuild the real CLI, then switches the stable preview address after a replacement reports Ready. The CLI continues to watch authored runtime inputs. A failed candidate leaves the last good preview available. The helper uses separate development caches and marked output roots and is excluded from published packages; installed `akibiyori serve` remains a runtime-only watcher. Changes to the helper itself require restarting the Make command:

```sh
make serve-docs
```

Open <http://127.0.0.1:8000/docs/>. Press Ctrl+C to stop the service. `PREVIEW_HOST` and `PREVIEW_PORT` select the bind address and port; use the printed Ready URL when choosing a custom port.

For a build that will be served below a URL path such as `/akibiyori-docs/`, run:

```sh
make serve-docs-prefix
```

That leading path is the URL prefix: `/docs/` becomes `/akibiyori-docs/docs/`. Open <http://127.0.0.1:8000/akibiyori-docs/docs/>. `PREVIEW_HOST` and `PREVIEW_PORT` select the local bind address and port. Ordinary `make docs` and `make docs-prefix` remain for static output used in inspection or deployment. See [Build and maintain](maintenance/) for the generated tree and ownership rules.
