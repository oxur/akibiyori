# Dependencies and support

Akibiyori builds with a pinned Rust dependency graph. This unreleased next-candidate source links the pinned Cobalt and Pagefind Rust libraries by default and includes the optional `live-preview` feature; explicit executable overrides remain available. The registered 0.1.0-rc1 candidate still uses separately installed native tools and does not include live preview. The maintainers and Akibiyori contributors review these inputs when preparing each release and when updating an engine or bundled resource.

## Supported build hosts

The 0.1.0-rc1 candidate's workflow is configured for Rust 1.95.0 on these GitHub-hosted runners:

| Runner | Rust target | Cobalt | Pagefind |
| --- | --- | --- | --- |
| macOS 15, Apple silicon | `aarch64-apple-darwin` | 0.20.4 | 1.5.2 |
| macOS 15, Intel | `x86_64-apple-darwin` | 0.20.4 | 1.5.2 |
| Ubuntu 24.04, ARM64 | `aarch64-unknown-linux-gnu` | 0.20.4 | 1.5.2 static musl binary |
| Ubuntu 24.04, x86_64 | `x86_64-unknown-linux-gnu` | 0.20.4 | 1.5.2 static musl binary |

The workflow checks the archive SHA-256 values before extracting the named Cobalt and Pagefind executables. It installs no runtime downloader or Node.js dependency. The 0.1.0-rc1 host matrix does not include Windows; Windows is not a tested support claim. A configured hosted workflow still needs an authorized repository and an actual passing run before its hosted result can be reported.

## Rust dependencies and security review

The direct Rust dependencies are declared in `Cargo.toml` and resolved by `Cargo.lock`. The generator uses Ammonia 4.2.5 for its fixed HTML allowlist, pulldown-cmark 0.13.6 for Markdown, Syntect 5.2.0 for bounded code highlighting, and yaml-rust2 0.13.0 for supported YAML input. The default `bundled-build` feature adds cobalt-bin 0.20.4, cobalt-config 0.19.9, Pagefind 1.5.2 and Tokio 1 for the owned worker runtime. The default `live-preview` feature links tiny_http 0.12.0, notify 9.0.0, ctrlc 3.5.0 and mime_guess 2.0.5; these provide the real local HTTP server, native OS watcher, CLI signal handler and content-type table. Cobalt is dual MIT/Apache-2.0; Pagefind is MIT. Cargo Audit checks the locked Rust graph against the RustSec advisory database; it does not scan native executables, browser bundles or every possible use of a dependency.

The historical S02 scan used cargo-audit 0.23.0 with RustSec database commit `4ef2df8e806a65e2f1ecc14f56f51249062b23d6` (2026-11-13), against the then-current pre-notify-9 graph. It scanned 413 crate dependencies and found no vulnerability advisories. It reported five allowed warnings for unmaintained crates, with no fixed upgrades listed. The complete historical run is retained at `target/arc17/slice02/cargo-audit-current.log`; it does not replace a current graph audit.

On 2026-12-03, cargo-audit 0.23.0 audited the next-candidate root `Cargo.lock` and the separate `tools/preview/Cargo.lock` against RustSec database commit `95ffa3a6ea9f8b8b614bc6c85eff2937f9cc758b`. The current root lock has no vulnerability findings and six unmaintained warnings: anymap2 0.13.0, bincode 1.3.3, chrono 0.4.45, proc-macro-error 1.0.4, unsafe-libyaml 0.2.11 and yaml-rust 0.4.5. The helper lock has no vulnerability findings or warnings. The first root scan found RUSTSEC-2026-0592 in url 2.5.8; the exact 2.5.9 update, with its required form_urlencoded 1.2.3 lock update, removed that finding. That first scan also reported pin-project-lite 0.2.17 as yanked; a subsequent no-fetch scan against the same advisory database did not report a yanked entry although the locked version was unchanged. The actual extracted-package consumer then showed that offline fresh lock generation could not select yanked 0.2.17 or 0.2.18. The root lock now uses transitive pin-project-lite 0.2.19, whose current crates.io index record is unyanked; this also allowed the retained consumer's real offline `cargo generate-lockfile` command to succeed. The final same-DB root scan still has zero vulnerabilities and six unmaintained warnings. These dated observations are preserved separately; the differing yanked reports are not attributed to the URL update or the RustSec database commit. No warning or vulnerability was ignored.

The expanded bundled-engine graph scan from S01 contained 386 crate dependencies and the same five maintenance warnings, before adding the preview HTTP and filesystem watcher dependencies. The older 150-package graph is also retained as an earlier historical scan; neither scan substitutes for the current candidate result.

| Crate | Advisory | Dependency path |
| --- | --- | --- |
| `anymap2` 0.13.0 | RUSTSEC-2026-0319 | `liquid-core`, used by Cobalt and `cobalt-config` |
| `bincode` 1.3.3 | RUSTSEC-2025-0141 | Syntect, used directly and by Cobalt's `engarde` |
| `chrono` 0.4.45 | RUSTSEC-2026-0543 | Cobalt's Atom Syndication and Sitemap dependencies |
| `proc-macro-error` 1.0.4 | RUSTSEC-2024-0370 | Pagefind's `rust-patch-derive` / `rust-patch` chain |
| `unsafe-libyaml` 0.2.11 | RUSTSEC-2024-0449 | `serde_yaml` 0.9, used by Cobalt and `cobalt-config` |
| `yaml-rust` 0.4.5 | RUSTSEC-2024-0320 | Syntect and Pagefind's `serde_yaml` 0.8 / `twelf` chain |

These warnings remain visible for maintainer review; they are not suppressed or treated as resolved. Current inverse paths are retained in the scan evidence; for example, `chrono` is used by Cobalt through `atom_syndication`/`rss` and `sitemap`, while Akibiyori's supported YAML reader's direct parser remains `yaml-rust2`. Maintain the existing policy of reviewing upstream replacements and migration impact before changing a dependency; this slice makes no broad maintenance migration.

An earlier dated scan of the 0.1.0-rc1 graph reported 150 packages and two unmaintained transitive crates through Syntect: bincode 1.3.3 (RUSTSEC-2025-0141) and yaml-rust 0.4.5 (RUSTSEC-2024-0320). That historical result does not describe or replace the expanded bundled-engine graph scan above. Rerun `cargo audit` with a refreshed advisory database before release and record any new advisories or maintenance warnings.

The earlier locked Ammonia 4.2.4 version appeared in RUSTSEC-2026-0533; the candidate updates that direct pin to upstream 4.2.5. The current Markdown sanitizer has a fixed explicit tag allowlist that excludes the advisory's raw-text gadget tags and removes SVG and MathML elements. This is a bounded applicability observation, not proof that every caller input is harmless or a substitute for keeping the dependency updated.

## Build engines and generated browser assets

Default builds use the Cobalt and Pagefind libraries and do not preflight executables. A nonempty `BuildOptions` path or CLI option selects the external executable route; those tools are checked against Cobalt 0.20.4 and Pagefind 1.5.2 before generation writes. With `--no-default-features`, an empty path resolves the corresponding command name through `PATH`. The existing CI workflow still exercises external tools from its pinned official archives; this local next-candidate change does not assert hosted CI results.

The bundled Pagefind API bypasses its documented CLI config-file and ordinary `PAGEFIND_*` option layers. Pagefind 1.5.2 still reads its upstream unstable `PAGEFIND_UNSTABLE_INDEX_CHUNK_SIZE` environment variable through that API. Akibiyori does not modify the process environment to suppress it.

Pagefind creates the site's local search JavaScript, CSS and WebAssembly data from the built HTML. The selected interface and browser/build components are recorded in the public source file `theme/vendor/pagefind-provenance.json`: Pagefind 1.5.2, Svelte 4.2.20, bcp-47 2.1.0, is-alphabetical 2.0.1, is-alphanumerical 2.0.1, is-decimal 2.0.1, adequate-little-templates 1.0.2 and mark.js 8.11.1. Akibiyori's own browser adapters are vanilla JavaScript under `theme/js/`. The selected browser dependency notices describe emitted browser assets, separate from the linked Rust dependency graph, and do not claim a complete source audit of all transitive WebAssembly code.

First-party and third-party license texts are retained in the package and emitted byte-for-byte into each generated Cobalt source tree under `licenses/akibiyori/`. The [complete third-party notice text](../../licenses/akibiyori/THIRD_PARTY_NOTICES.txt) and the corresponding `vendor/`, `pacific/` and `examples/` texts travel with the completed site. This preserves the generic `/licenses/` route for a site's own content. Authors remain responsible for records and notices for their own custom assets and themes.

## Refresh and release review

At each release, maintainers and Akibiyori contributors should:

1. Review `Cargo.lock` with the current RustSec database and inspect every vulnerability or warning, including its inverse dependency chain and production use.
2. Check upstream Rust release notes, Cobalt and Pagefind release pages, runner labels, archive names, archive digests and required archive members.
3. Review Pagefind's pinned source tag and lockfiles; verify package archive integrity, license text and provenance before updating any selected browser component.
4. Refresh the recorded source versions, notice bytes, workflow pins and public documentation together, preserving existing license text and attribution.
5. Run `make check`, `make example`, `make example-prefix`, `make docs`, `make docs-prefix`, `make serve-docs`, `make serve-docs-prefix`, and `cargo publish --dry-run --locked` on the clean candidate; inspect the generated notices in root and prefixed sites.

The workflow audits on pushes, pull requests and manual dispatch; it has no scheduled scan. Maintainers own the review at every dependency or release update. A passing local Docker build does not establish that GitHub-hosted CI has passed, and package dry-run success does not publish the crate. The registry command remains gated on its separately authorized release.
