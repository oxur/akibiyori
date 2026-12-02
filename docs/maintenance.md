# Build and maintain

## Keep builds reproducible

The repository's `Cargo.lock` pins the Rust dependency graph. Use `--locked` for local install or build commands. The default build uses bundled Cobalt 0.20.4 and Pagefind 1.5.2 libraries; external executables are optional overrides. Akibiyori does not fetch tools or make requests to the example endpoints; each built site has its own generated search index. Make leaves `COBALT` and `PAGEFIND` empty by default so the CLI selects bundled engines. To exercise external tools, set their paths for that command, for example `COBALT=/opt/tools/cobalt PAGEFIND=/opt/tools/pagefind make docs`.

`make example`, `make planets-example`, `make kubernetes-example`, and `make petstore-example` exercise the four public demos. Each has a `-prefix` variant. `make docs` builds the project documentation alone; `make demo-site` assembles the project docs and all four demos. Add `-prefix` to the hub targets to build beneath `/akibiyori-docs`. For a live all-owner preview, use `make serve-demo-site` or `make serve-demo-site-prefix`.

The assembled hub passes one `SHOWCASE_MANIFEST` (defaulting to `akibiyori-showcase.json`) and its exact five site IDs to `build-showcase`, so readers can move between Docs, the OpenAPI demo category, and each API's own overview. The builder keeps each owner's source and Pagefind index separate, validates the merge inventory, and writes one shared static tree. Before replacing a marked output, the script builds into a fresh sibling directory on the same filesystem and retains the prior output and marker until the candidate is ready. If promotion fails, it attempts to restore the previous pair. A failed managed build discards its private candidate and leaves a fresh requested output unpublished; any previous marked output remains in place. Direct `build-showcase` calls write to the caller's output and may leave partial files after a later engine or filesystem failure. The standalone `example` and per-demo targets omit showcase context and keep their local navigation. See [site configuration](../configuration/) for the manifest and CLI options.

## Understand documentation build output

The docs targets use separate Make output directories: `target/project-docs-build` for `make docs` and `target/project-docs-prefix-build` for `make docs-prefix`. These names are Make conventions that keep the two builds separate; the generator does not require those names. A direct CLI caller chooses the build directory with `--output` and the URL prefix with `--base-path`. A URL prefix is the leading path used by a site hosted below a domain root; for example, the page at `/docs/` becomes `/akibiyori-docs/docs/` when the prefix is `/akibiyori-docs/`.

Each build directory has two stages:

```text
target/project-docs-build/
├── source/    generated Cobalt configuration, Markdown, layouts and assets
└── site/      completed site to preview or deploy

target/project-docs-prefix-build/
├── source/    generated Cobalt input for the prefixed build
└── site/
    └── akibiyori-docs/
        └── docs/
            └── index.html
```

Akibiyori generates the files under `source/`. The selected Cobalt engine reads that directory and writes the finished pages and assets into `site/`; the selected Pagefind engine then indexes the served site directory. These are successive pipeline stages, not two separate websites to publish. The deployable tree is `site/`. Keeping `source/` lets you inspect or reuse the generated Cobalt project separately from its final HTML—for example, to examine the generated configuration and Markdown or to run Cobalt again while adjusting its project files.

The file-to-URL mapping shows which directory belongs at the server root:

| Build | File in generated site | URL |
| --- | --- | --- |
| `make docs` | `target/project-docs-build/site/docs/index.html` | `/docs/` |
| `make docs-prefix` | `target/project-docs-prefix-build/site/akibiyori-docs/docs/index.html` | `/akibiyori-docs/docs/` |

For local iteration in a consumer project, use `akibiyori serve --config config.json --output target/preview`; it builds and serves the project, watches declared runtime inputs, and keeps the last successful tree after a later build error. Add `--base-path /weather-docs` for a prefix. The preview service maps prefixed URLs to the matching generated subtree. A stopped preview may reuse its matching managed output for the same config and base path; it refuses unrelated existing roots, while an ordinary static build still needs an absent or empty output. `--assets DIR` selects a dedicated real directory relative to the caller's working directory; preview merges noncolliding files into served `assets/`, while ordinary static builds still use the explicit copy-after-build commands below. `--no-watch` still builds and serves the initial site. Installed CLI previews watch authored inputs; renderer or embedded theme changes require rebuilding and restarting that CLI.

From this repository, `make serve-docs`, `make serve-docs-prefix`, `make serve-demo-site` and `make serve-demo-site-prefix` run the contributor supervisor. The helper watches the finite Rust, theme, manifest/lock and embedded-resource inputs, invokes Cargo to rebuild the real CLI, then starts a candidate before switching the stable front listener. The existing CLI handles authored-input watching and page serving. `DEV_SUPERVISOR_TARGET` stores the helper's Cargo artifacts, `DEV_ENGINE_TARGET` stores real Akibiyori builds, and the four `DEV_*_OUTPUT` paths hold separate managed preview roots. `CARGO_TARGET_DIR` independently selects the root Make build cache. Changes to `tools/preview/` itself require restarting the Make command. The helper is excluded from published archives and is not a runtime prerequisite for package consumers.

For an ordinary static `build`, keep authored content and custom files in the original project directory. Akibiyori's config has no generic asset-copy setting, so copy author-owned assets into a new output only after the build succeeds. The `serve --assets DIR` option can stage a selected directory during local preview:

```sh
akibiyori build --config config.json --output target/local-build
cp -R assets target/local-build/site/assets
```

For a prefixed static output, stage files beneath the prefix in the site tree. For example, with `--base-path /weather-docs`, copy to `target/prefix-build/site/weather-docs/assets/`. The physical-to-URL mapping is:

| Output file | Public URL |
| --- | --- |
| `site/index.html` | `/` |
| `site/assets/station.svg` | `/assets/station.svg` |
| `site/weather-docs/index.html` | `/weather-docs/` |
| `site/weather-docs/assets/station.svg` | `/weather-docs/assets/station.svg` |

Do not copy over generated CSS, scripts, fonts or the Pagefind bundle. For a direct Cobalt pipeline, run `akibiyori generate`, copy the original `assets/` into generated `source/`, run `cobalt build --config _cobalt.yml --destination ../site` from that source directory, then run `pagefind --site target/manual-build/site`. Cobalt copies non-page source files into its destination. This leaves authors editing the original input and keeps generated Cobalt source disposable. Pagefind searches the resulting HTML, not the contents of arbitrary downloads.

To revise content as a static deployment build, use a new output directory such as `target/local-build-v2`. The ordinary build CLI requires an absent or empty output root. A later Cobalt/Pagefind failure can leave partial output; inspect it and remove only a task-owned directory. Do not overwrite or adopt an unrelated directory, and do not use blanket cleanup commands. For manual preview of static output, serve the containing `site/` directory; for prefixed builds, serving the inner prefix directory would drop the URL prefix.

## Respect output ownership

The native Akibiyori CLI requires its build output to be absent or an empty real directory. Make recipes use ownership markers for their managed outputs. The demo-site script also refuses a symlink or an output that it cannot prove it owns; inspect such a path rather than deleting or adopting it. A failed direct build may leave partial output without a success marker; a failed managed hub assembly discards its private candidate and does not publish a new output or marker. Remove only a confirmed task-owned output, then rerun.

`make clean-example` removes only the existing marked example outputs. It does not promise to clean arbitrary directories or user data. The documentation/demo hub uses its own marked output; do not point it at a source checkout or a directory containing unrelated files.

## Read changes as source changes

Before updating an example, check its pinned source, contract route counts, license and notices. Keep the original input and any separately identified correction distinct. A rendered summary or generated sample is a bounded reading aid, not proof of full OpenAPI/JSON Schema validity. See [public fixture provenance](../public-fixtures/) and [credits](../credits/).

## Refresh dependencies, native tools and notices

The [Dependencies and support](../dependencies/) guide records the RustSec review, supported CI host matrix, pinned engine libraries and external-tool archives, and selected Pagefind browser components. Maintainers and Akibiyori contributors own review at each dependency change and release; the workflow runs on pushes, pull requests and manual dispatch, without a scheduled scan.

When updating a native tool, verify its official release archive URL, checksum and member path, then update the CI pin and support documentation together. For Rust dependencies, inspect the current Cargo.lock with the real RustSec database and examine each reported dependency chain; retain warnings that are not resolved and do not blanket-ignore them. When a Pagefind or browser component changes, verify the upstream lockfile, package integrity, license bytes, provenance and copied output path before replacing its notice.

Generated sites include the complete `licenses/akibiyori/` notice tree. Deploy the entire completed `site/`, including that directory and the applicable URL-prefix subtree. A custom theme or author-owned asset has its own license and provenance responsibilities. Akibiyori does not fetch tools at runtime, and Pagefind indexes built HTML rather than arbitrary CSV, PDF or other downloads.
