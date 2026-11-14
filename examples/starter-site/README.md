# Weather Station starter

This complete neutral starter demonstrates one OpenAPI operation and model, three authored routes, a Botanist Dark/Light Deploy pair, and two small author-owned assets.

## Preview this site

Install the local next-candidate Akibiyori package and confirm the CLI is available:

```sh
akibiyori --version
```

Its default Cargo-built CLI includes the Cobalt 0.20.4 and Pagefind 1.5.2 engines, so this site's ordinary build needs no separate native executables. The registered 0.1.0-rc1 package remains an earlier candidate and still requires both tools. Optional `--cobalt` or `--pagefind` overrides select external executables; see the complete distribution's [installation guide](../../docs/install.md) for the supported pins.

Copy this complete directory to a fresh location outside the Akibiyori checkout, then run the installed CLI and stage this starter's author-owned files:

```sh
cp -R /path/to/akibiyori/examples/starter-site /path/to/weather-docs
cd /path/to/weather-docs
akibiyori serve --config config.json --output target/local-preview --assets assets
```

Open <http://127.0.0.1:8000/> and follow the guide, image and CSV download links. `serve` builds with the default bundled engines, copies the optional author assets, and watches declared runtime inputs; edits publish a complete site, while a failed edit leaves the last good site available. Stop the service with Ctrl+C. For a static deployable build, use `akibiyori build` and stage `assets/` beneath the served directory after the build succeeds. Keep the original starter as the source of truth. If you have the complete distribution, `docs/quickstart.md` has separate prefix and direct-Cobalt examples.

The image and CSV are illustrative static files. Nothing here contacts a station or represents live readings.
