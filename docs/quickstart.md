# Quick start

## Build a site as a consumer

Install the local candidate as described in [Install](../install/). Copy the complete `examples/starter-site/` directory from a checkout or extracted package to a fresh `weather-docs` directory **outside the Akibiyori checkout**. The default next-candidate build uses bundled engines; explicitly supplied `--cobalt` or `--pagefind` paths select external tools:

```sh
cp -R /path/to/akibiyori/examples/starter-site /path/to/weather-docs
cd /path/to/weather-docs
akibiyori --version
akibiyori serve --config config.json --output target/local-preview --assets assets
```

The starter contains `config.json`, `contracts/weather.json`, `content/index.md`, `content/guide.md`, `content/reference.md`, and `assets/`. The configuration reads contract and Markdown source paths relative to itself. Its authored routes are `/`, `/guide/reading-a-reading/`, and the required `/reference/` overview; routes are public URLs, not source filenames. The home page uses a relative guide link and shows the station image. The guide links back to the API operation and model and has a stable `#sample-readings` heading anchor.

`serve` runs the complete build and keeps the local site available while it watches the declared author inputs. `--assets assets` selects this dedicated real asset directory relative to the caller's working directory and binds it to its physical location when the preview starts. It merges noncolliding image and CSV files into served `assets/` on each successful build. Open <http://127.0.0.1:8000/> and follow the guide's image and CSV download links. A successful edit publishes a complete new site; an invalid edit reports an error while the last successful site stays available. If a parent symlink for `assets` is redirected to a different directory, the preview reports a build failure and keeps serving the last good site. Restore the original physical path to recover, or stop and restart the preview to select another assets directory. The output path is also bound to its OS-resolved physical location before ownership state is created; path segments after a symlink follow normal operating-system resolution. `--no-watch` still builds and serves the initial site. Stop the service with Ctrl+C. Compiled renderer or theme changes require stopping the running service, rebuilding the CLI, and starting it again.

### Build a complete showcase

When one manifest owns multiple sites, use `build-showcase` or `serve-showcase` to build every owner and compose the result. The package exposes the same build through `ShowcaseBuildOptions` and `build_showcase` for Rust callers. The Docs owner and route determine the Ready URL; each site's mount remains part of its public path.

```sh
akibiyori build-showcase --manifest showcase.json --output target/showcase
akibiyori serve-showcase --manifest showcase.json --output target/showcase-preview
```

The preview watches the manifest and current owners' declared inputs. An invalid edit reports a build error and leaves the last complete composition available while the input is repaired. Whole-showcase serving uses each member's declared brand icon, icon pack or theme assets; the separate `serve --assets` option is for a standalone project. See [showcase configuration](../configuration/#optional-showcase-context) for ownership and Rust options.

### Build below a URL prefix

For a site hosted below `/weather-docs/`, start a separate preview with its own output root:

```sh
akibiyori serve --config config.json --output target/prefix-preview --base-path /weather-docs --assets assets
```

Open <http://127.0.0.1:8000/weather-docs/>. The preview serves the correct prefix route and copies assets under that prefix. For deployment, use the ordinary `build` command and deploy the completed `site/` subtree appropriate for your host's mount point; DNS and hosting configuration are outside this example. Press Ctrl+C before continuing to the manual build below.

### Generate Cobalt source directly

`generate` writes source only; it does not run either build engine. This manual Cobalt route uses the separately installed Cobalt and Pagefind executables. A normal next-candidate `akibiyori build` uses bundled engines and needs neither executable. To stage assets before the manual copy step, from the starter directory run:

```sh
akibiyori generate --config config.json --output target/manual-build/source
cp -R assets target/manual-build/source/assets
(cd target/manual-build/source && cobalt build --config _cobalt.yml --destination ../site)
pagefind --site target/manual-build/site
```

Cobalt mirrors non-page source files into its destination. Pagefind indexes the built HTML and its labels; this does not claim to index CSV or other file contents. Generated source is disposable: edit the original files under `content/` and `assets/`, then generate into a new output. To rebuild after changing content, use a fresh path such as `target/local-build-v2`; the CLI accepts an absent or empty output directory, and a later engine failure may leave partial output. Inspect and remove only a directory you can prove this task owns; never use a blanket cleanup command.

### Rebuild after editing a page

While `serve` is running in the external `weather-docs` directory, edit the original guide. The preview rebuilds after the saved input changes; no separate copy or build command is needed. If the edit makes the input invalid, the last good site remains available until the next valid edit. To make a separate deployable comparison build, stop the preview and use a fresh output:

```sh
printf '\n\nThis guide now includes a fresh local field note.\n' >> content/guide.md
akibiyori build --config config.json --output target/local-build-v2
cp -R assets target/local-build-v2/site/assets
```

The new build leaves the previous output unchanged. To inspect this manually built output, Python 3's `http.server` is optional; serve the containing `target/local-build-v2/site` directory. Always edit the original source and choose an absent or intentionally empty output; partial engine failures need inspection rather than blanket deletion.

Use one visible H1 per page. This starter has no authored frontmatter; if adding frontmatter, use one complete leading `---` block. Akibiyori strips it and emits its own complete Cobalt metadata with `templated: false`. Use route-relative links rather than source filenames or localhost URLs so navigation keeps working under the prefix. The authored Markdown is trusted site source; do not place untrusted input in it. See [Author Markdown](../authoring/) and [Configure a site](../configuration/) for the complete rules.

## Contributor builds

## Preview Akibiyori's project docs

From the repository root, build these docs with the default bundled engines:

```sh
make serve-docs
```

This target builds and serves the project docs through the repository contributor supervisor. Open the printed Ready URL and press Ctrl+C when finished. The supervisor uses the real Cargo build and Akibiyori CLI, keeping one front URL while it replaces the backend after Rust or embedded theme changes. Failed replacement builds keep the last good preview. Installed `akibiyori serve` continues to watch authored runtime inputs only; this Make behavior is repository tooling and is not included in the published package.

To preview below a URL path such as `/akibiyori-docs/`, use:

```sh
make serve-docs-prefix
```

The leading path is the URL prefix, so `/docs/` becomes `/akibiyori-docs/docs/`. `PREVIEW_HOST` and `PREVIEW_PORT` can change the local bind address and port.

Open <http://127.0.0.1:8000/akibiyori-docs/docs/>. The ordinary `make docs` and `make docs-prefix` targets remain available when you need static output for inspection or deployment. See [Build and maintain](../maintenance/) for output mapping and [Install](../install/) for optional external-tool overrides.

## Build the Observatory tutorial

The Observatory tutorial demonstrates Akibiyori's generated reader using a small example contract:

```sh
make example
make example-prefix
```

The root output is `target/example/observatory-build/site`; the prefix output is `target/example/observatory-prefix-build/site` and uses `/akibiyori-test`. In the prefix output, `site/akibiyori-test/index.html` maps to `/akibiyori-test/` when `site/` is the server root. The recipe builds the actual Akibiyori CLI and uses its bundled build engines by default; it makes no request to the example API.

The site introduces the [Observatory tutorial API](../../reference/) and its [two operations](../../reference/operations/). To follow a complete schema path, read the [walkthrough](../reading-an-observation/), open the generated [ObservationEnvelope](../../reference/models/catalog/ObservationEnvelope/) model, and follow the links to the selected observation variant and `Calibration.calibration_epoch`. The page-local [search view](../../search/) uses the generated content's own index.

## Build and preview the five-site showcase

The complete local showcase combines project Docs with four separately built examples:

```sh
make demo-site
make demo-site-prefix
```

The outputs are `target/demo-site/root/site` and `target/demo-site/prefix/site`. The prefix tree includes `akibiyori-docs/`; for example, `site/akibiyori-docs/docs/index.html` maps to `/akibiyori-docs/docs/` when `site/` is the server root. One `build-showcase` call builds each owner through the normal pipeline and composes the resulting files after collision validation. Each owner keeps its own contracts, routes and Pagefind index. The [project Docs overview](../) has the docs-only preview commands, and [Build and maintain](../maintenance/) explains the complete output mapping.

For an all-owner live preview with watched recovery, run:

```sh
make serve-demo-site
make serve-demo-site-prefix
```

The first prints a Ready URL ending in `/docs/`; the second uses `/akibiyori-docs/docs/`. The contributor supervisor watches compiled Rust/theme inputs and replaces the actual CLI behind one front URL; the CLI continues to watch the manifest and all owners' declared configs, contracts, pages, icons and theme inputs. A valid authored edit publishes the whole composition; a later invalid edit reports `BuildFailed` while the last complete site stays available. Stop either preview with Ctrl+C before starting the other, or set `PREVIEW_PORT` to use another port.

The composed Theme picker offers eighteen profiles sorted alphabetically by displayed label. Pacific's labels correspond to the stable `pacific-day` and `pacific-night` IDs. It starts on Maple & Mist Light, and the saved Theme choice is shared by root members and separately by prefix members. The standalone `make docs` target builds Akibiyori Docs alone with its existing Fuma Dark default; standalone Botanist targets keep the Observatory's two-profile Botanist Night/Day Deploy pair and System mode.

To assemble another valid manifest, set `SHOWCASE_MANIFEST=/path/to/manifest.json` before a static Make target; it requires the same five fixed owner IDs. The script builds a candidate in a fresh sibling directory and replaces a previous marked output only after the complete composition succeeds. These commands build local static examples and make no network request to an example API.

<h2 id="build-a-botanist-demo-from-an-external-copy">Build a Botanist Demo from an external copy</h2>

This walkthrough copies only the Observatory's authored content, contract directory and Botanist config to a fresh directory outside the checkout. From the repository root, run the real CLI with its default build engines:

```sh
botanist_site=$(mktemp -d)
cp -R examples/observatory/content examples/observatory/contracts "$botanist_site/"
cp examples/observatory/config-theme-botanist.json "$botanist_site/config.json"

cargo run --locked -- build \
  --config "$botanist_site/config.json" \
  --output "$botanist_site/root-build" \
  --theme-mode demo

cargo run --locked -- build \
  --config "$botanist_site/config.json" \
  --output "$botanist_site/prefix-build" \
  --base-path /botanist-preview \
  --theme-mode demo
```

The first output serves from `$botanist_site/root-build/site` at `/`; the second serves from `$botanist_site/prefix-build/site` at `/botanist-preview/`. Serve each containing `site` directory as the web root. The root build includes `/docs/reading-an-observation/`, `/reference/` and `/search/`; the prefix build includes `/botanist-preview/docs/reading-an-observation/`, `/botanist-preview/reference/` and `/botanist-preview/search/`. Both output directories are distinct and new for this example. The built-in Botanist family supplies its profile values, stylesheet and existing font dependencies, so the copied directory needs no theme, CSS or font files.

The Theme control in this Demo offers Botanist Day and Botanist Night, and initially shows Night because the config's mapped Deploy Dark profile is Night. The operating-system preference does not choose the initial Demo profile. Without `--theme-mode demo`, the copied config keeps its original two-profile Deploy pair and `mode: system`, which maps Dark to Night and Light to Day. This CLI override does not change either standalone Make target or the composed showcase.

## Deploy the generated notices

Deploy the complete built site tree, including `licenses/akibiyori/`, so the generated first-party and third-party notice text travels with the pages and Pagefind files. For a prefixed site, keep the prefix directory and notices under that same `site/` root. Akibiyori does not download build engines at runtime; CSV and other attachment contents are not indexed. See [Dependencies and support](../dependencies/) for engine, host and notice details. Keep separate provenance and license records for your own custom assets and themes.
