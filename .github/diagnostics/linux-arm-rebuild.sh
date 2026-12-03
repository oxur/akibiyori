#!/usr/bin/env bash
set -euo pipefail
umask 077

die() {
    printf 'diagnostic setup error: %s\n' "$*" >&2
    exit 2
}

: "${RUNNER_TEMP:?RUNNER_TEMP is required}"
: "${RUNNER_OS:?RUNNER_OS is required}"
: "${RUNNER_ARCH:?RUNNER_ARCH is required}"
: "${GITHUB_SHA:?GITHUB_SHA is required}"

[[ "$RUNNER_OS" == Linux ]] || die "RUNNER_OS must be Linux"
[[ "$RUNNER_ARCH" == ARM64 ]] || die "RUNNER_ARCH must be ARM64"
[[ "$(uname -s)" == Linux ]] || die "uname -s must be Linux"
case "$(uname -m)" in
    aarch64|arm64) ;;
    *) die "uname -m must be aarch64 or arm64" ;;
esac

command -v timeout >/dev/null 2>&1 || die "GNU timeout is unavailable"
timeout_version="$(timeout --version 2>&1 | sed -n '1p')"
[[ "$timeout_version" == *"GNU coreutils"* ]] || die "timeout is not GNU coreutils: $timeout_version"

repo="${GITHUB_WORKSPACE:-$PWD}"
repo="$(cd "$repo" && pwd -P)"
head="$(git -C "$repo" rev-parse HEAD)"
[[ "$head" == "$GITHUB_SHA" ]] || die "checked out HEAD does not match GITHUB_SHA"
checkout_status="$(git -C "$repo" status --porcelain --untracked-files=normal)"
[[ -z "$checkout_status" ]] || die "checkout is not clean at diagnostic entry"

runner_temp="$(cd "$RUNNER_TEMP" && pwd -P)"
evidence="$runner_temp/akibiyori-linux-arm-diagnostic"
[[ ! -e "$evidence" && ! -L "$evidence" ]] || die "evidence directory already exists"
mkdir -m 700 "$evidence" || die "cannot exclusively create evidence directory"

{
    printf 'run_id=%s\n' "${GITHUB_RUN_ID:-unknown}"
    printf 'run_attempt=%s\n' "${GITHUB_RUN_ATTEMPT:-unknown}"
    printf 'requested_sha=%s\n' "$GITHUB_SHA"
    printf 'checked_out_sha=%s\n' "$head"
    printf 'runner_os=%s\n' "$RUNNER_OS"
    printf 'runner_arch=%s\n' "$RUNNER_ARCH"
    uname -s
    uname -m
    uname -a
    printf 'timeout_version=%s\n' "$timeout_version"
    git --version
    sha256sum \
        "$repo/Cargo.toml" \
        "$repo/Cargo.lock" \
        "$repo/tools/preview/Cargo.toml" \
        "$repo/tools/preview/Cargo.lock" \
        "$repo/src/serve.rs" \
        "$repo/tests/serve.rs"
} >"$evidence/run-context.txt" 2>&1

set +e
timeout --signal=TERM --kill-after=10s 1180s \
    bash -c '
        set -euo pipefail
        evidence="$1"
        repo="$2"
        cd "$repo"

        set +e
        rustup toolchain install 1.95.0 --profile minimal \
            >"$evidence/rust-setup.log" 2>&1
        setup_status=$?
        set -e
        printf "%s\n" "$setup_status" >"$evidence/rust-setup.exit-code"
        if [[ "$setup_status" -ne 0 ]]; then
            exit "$setup_status"
        fi

        rustc +1.95.0 --version >"$evidence/rustc-version.txt" 2>&1
        cargo +1.95.0 --version >"$evidence/cargo-version.txt" 2>&1

        set +e
        env \
            COBALT= \
            PAGEFIND= \
            RUST_BACKTRACE=1 \
            CARGO_TARGET_DIR="$repo/target/diagnostics/linux-arm-rebuild" \
            cargo +1.95.0 test --locked --test serve -- --nocapture --test-threads=1 \
            >"$evidence/test.stdout" 2>"$evidence/test.stderr"
        test_status=$?
        set -e
        printf "%s\n" "$test_status" >"$evidence/cargo-test.exit-code"
        exit "$test_status"
    ' linux-arm-rebuild "$evidence" "$repo" \
    >"$evidence/timeout.stdout" 2>"$evidence/timeout.stderr"
timeout_status=$?
set -e
printf '%s\n' "$timeout_status" >"$evidence/timeout.exit-code"

{
    printf 'timeout_exit=%s\n' "$timeout_status"
    if [[ -f "$evidence/rust-setup.exit-code" ]]; then
        printf 'rust_setup_exit=%s\n' "$(<"$evidence/rust-setup.exit-code")"
    fi
    if [[ -f "$evidence/cargo-test.exit-code" ]]; then
        printf 'cargo_test_exit=%s\n' "$(<"$evidence/cargo-test.exit-code")"
    fi
} >"$evidence/outcome.txt"

printf '%s\n' '--- Linux ARM diagnostic outcome ---'
cat "$evidence/run-context.txt" "$evidence/outcome.txt"
for file in rust-setup.log test.stdout test.stderr timeout.stdout timeout.stderr; do
    if [[ -f "$evidence/$file" ]]; then
        printf '%s\n' "--- $file ---"
        cat "$evidence/$file"
    fi
done

exit "$timeout_status"
