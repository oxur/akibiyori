# Package and release checks

Akibiyori's Cargo package contains the CLI, reusable Rust library, bundled layouts, styles, JavaScript adapters, fonts, built-in theme families, notices, and the public examples used by its embedded resources. The package deliberately excludes repository-only `AGENTS.md`, `.github` workflow material, and ignored image drafts. Cargo's normal ignore rules also apply; inspect the actual archive whenever that policy changes.

The compressed package has a 10 MB upper bound in the real package-consumer check. This keeps the shipped resource set deliberate while leaving room above the current archive; if a future first-party resource needs more space, review its necessity, licensing, and consumer cost before changing the bound.

## Check a local package

Run these commands from a clean committed candidate with the supported Rust toolchain:

```sh
cargo package --locked
cargo publish --dry-run --locked
make package-check
```

`cargo package` verifies a pristine extracted build by default. The package consumer test extracts the resulting `.crate`, installs it under a temporary Cargo root, and builds a neutral external site with the installed `akibiyori` and default bundled engines, without Cobalt or Pagefind on the runtime `PATH`. It also verifies an explicit-tool prefix build using the actual supported executables, compiles independent Rust library consumers from the extracted package, and confirms the installed CLI still works after moving the extracted package source. The composed consumer uses `build_showcase` from an external crate, then serves and edits a two-owner composition with the installed `serve-showcase` command. The same frozen archive receives locked offline checks for no-default, bundled-only and live-only feature selections, plus no-default library tests. The next-candidate source includes local preview under the default `live-preview` feature; the published RC1 does not. Package checks do not publish or install into the default Cargo root.

The [installation guide](../install/) describes installing the current local package and checking Cargo's selected bin/PATH installation. For the 0.1.0-rc1 pre-release, the registry command is `cargo install akibiyori --version '=0.1.0-rc1' --locked`; verify that exact version is listed on crates.io before using it. Local package checks do not establish registry availability or test registry installation. This source tree's bundled-engine behavior remains an unreleased next-candidate change; the published RC1 keeps its external-tool prerequisites.

## Release authority

Package and dry-run success do not publish a package. Registry upload, GitHub repository configuration, hosted CI dispatch, tags, and public announcements require their separately authorized release steps. Keep first-party copyright ownership and third-party notices accurate in the final archive. Local package, feature and audit checks do not establish hosted CI results; inspect all configured runner outcomes for the exact source commit before making a platform-support claim.

## Native support and notice checks

The [Dependencies and support](../dependencies/) guide records the four configured macOS/Linux runner targets, Rust 1.95.0, Cobalt 0.20.4, Pagefind 1.5.2 and the release/update review steps. Check the actual workflow results for each hosted target before claiming CI success; a local build or package dry run is not a hosted run.

Every generated Cobalt source tree carries the current license and attribution text in `licenses/akibiyori/`. Package consumers should deploy the complete generated `site/` tree, including notices under the selected prefix. Review the full package archive and generated root/prefix sites when a bundled resource, dependency, native tool or notice changes. Registry publication remains a separate authorized release action.
