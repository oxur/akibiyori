#!/bin/sh
set -eu

usage() {
  printf '%s\n' "usage: $0 root|prefix OUTPUT" >&2
  exit 2
}

[ "$#" -eq 2 ] || usage
mode=$1
requested_output=$2
case "$mode" in
  root) base_path='' ;;
  prefix) base_path='/akibiyori-docs' ;;
  *) usage ;;
esac
[ -n "$requested_output" ] || usage
case "$requested_output" in
  /|.|..|*/.|*/./*|*/..|../*|*/../*)
    printf 'refusing unsafe output path: %s\n' "$requested_output" >&2
    exit 1
    ;;
esac

repo_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
case "$requested_output" in
  /*) lexical_output=$requested_output ;;
  *) lexical_output=$(pwd -P)/$requested_output ;;
esac

guard_output_namespace() {
  guard_candidate=$1
  case "$guard_candidate" in
    "$repo_root"/target/demo-site/root|"$repo_root"/target/demo-site/prefix) ;;
    "$repo_root"/*)
      printf 'refusing output inside the source checkout: %s\n' "$guard_candidate" >&2
      return 1
      ;;
  esac
  case "$repo_root" in
    "$guard_candidate"/*)
      printf 'refusing output above the source checkout: %s\n' "$guard_candidate" >&2
      return 1
      ;;
  esac
  case "$guard_candidate" in
    /|"$repo_root"|"$HOME")
      printf 'refusing unsafe output path: %s\n' "$guard_candidate" >&2
      return 1
      ;;
  esac
}

resolve_prospective_output() (
  probe_parent=$1
  requested_name=$2
  missing_suffix=''
  while :; do
    if [ -L "$probe_parent" ] && [ ! -e "$probe_parent" ]; then
      printf 'refusing broken output-parent symlink: %s\n' "$probe_parent" >&2
      exit 1
    fi
    if [ -e "$probe_parent" ]; then
      if [ ! -d "$probe_parent" ]; then
        printf 'refusing non-directory output parent: %s\n' "$probe_parent" >&2
        exit 1
      fi
      canonical_parent=$(CDPATH= cd -- "$probe_parent" && pwd -P) || {
        printf 'cannot resolve output parent: %s\n' "$probe_parent" >&2
        exit 1
      }
      break
    fi
    missing_component=$(basename -- "$probe_parent")
    case "$missing_component" in
      ''|.|..)
        printf 'refusing invalid output-parent component: %s\n' "$probe_parent" >&2
        exit 1
        ;;
    esac
    missing_suffix="/$missing_component$missing_suffix"
    next_parent=$(dirname -- "$probe_parent")
    if [ "$next_parent" = "$probe_parent" ]; then
      printf 'cannot resolve output parent: %s\n' "$probe_parent" >&2
      exit 1
    fi
    probe_parent=$next_parent
  done
  if [ "$canonical_parent" = / ]; then
    if [ -n "$missing_suffix" ]; then
      printf '/%s/%s\n' "${missing_suffix#/}" "$requested_name"
    else
      printf '/%s\n' "$requested_name"
    fi
  else
    printf '%s%s/%s\n' "$canonical_parent" "$missing_suffix" "$requested_name"
  fi
)

guard_output_namespace "$lexical_output"
output_parent=$(dirname -- "$lexical_output")
output_name=$(basename -- "$lexical_output")
[ "$output_name" != '.' ] && [ "$output_name" != '..' ] || {
  printf 'refusing unsafe output path: %s\n' "$requested_output" >&2
  exit 1
}
if ! prospective_output=$(resolve_prospective_output "$output_parent" "$output_name"); then
  exit 1
fi
guard_output_namespace "$prospective_output"
output=$prospective_output
marker="$output.owned"
marker_value="akibiyori:demo-site:$mode:v1"
marker_matches() {
  [ -f "$1" ] && [ ! -L "$1" ] && [ "$(wc -l < "$1")" -eq 1 ] && [ "$(cat "$1")" = "$2" ]
}

if [ -L "$output" ]; then
  printf 'refusing symlink output: %s\n' "$output" >&2
  exit 1
elif [ -e "$output" ]; then
  if [ ! -d "$output" ] || ! marker_matches "$marker" "$marker_value"; then
    printf 'refusing to remove unowned output: %s\n' "$output" >&2
    exit 1
  fi
elif [ -e "$marker" ] || [ -L "$marker" ]; then
  if ! marker_matches "$marker" "$marker_value"; then
    printf 'refusing to remove unowned marker: %s\n' "$marker" >&2
    exit 1
  fi
fi

: "${AKIBIYORI:?set AKIBIYORI to the real built Akibiyori executable}"
: "${COBALT:=}"
: "${PAGEFIND:=}"
: "${SHOWCASE_MANIFEST:=$repo_root/akibiyori-showcase.json}"
[ -x "$AKIBIYORI" ] || {
  printf 'Akibiyori executable is not executable: %s\n' "$AKIBIYORI" >&2
  exit 1
}

site_ids='docs observatory planets kubernetes petstore'
expected_sites=$(printf '%s\n' $site_ids | paste -sd, -)

mkdir -p "$output_parent"
output_parent=$(CDPATH= cd -- "$output_parent" && pwd -P) || {
  printf 'cannot resolve created output parent: %s\n' "$requested_output" >&2
  exit 1
}
output="$output_parent/$output_name"
guard_output_namespace "$output"
marker="$output.owned"
if [ -L "$output" ]; then
  printf 'refusing symlink output: %s\n' "$output" >&2
  exit 1
elif [ -e "$output" ]; then
  if [ ! -d "$output" ] || ! marker_matches "$marker" "$marker_value"; then
    printf 'refusing to replace unowned output: %s\n' "$output" >&2
    exit 1
  fi
elif [ -e "$marker" ] || [ -L "$marker" ]; then
  if ! marker_matches "$marker" "$marker_value"; then
    printf 'refusing to replace unowned marker: %s\n' "$marker" >&2
    exit 1
  fi
fi

had_output=no
[ -e "$output" ] && had_output=yes
had_marker=no
[ -e "$marker" ] && had_marker=yes
stage_root=$(mktemp -d "$output_parent/.akibiyori-demo-site.XXXXXX")
candidate="$stage_root/candidate"
candidate_marker="$stage_root/candidate.owned"
backup_output="$stage_root/previous-output"
backup_marker="$stage_root/previous-marker"
committed=no
promoted_output=no
promoted_marker=no
preserve_stage=no

cleanup() {
  status=$?
  trap - EXIT HUP INT TERM
  set +e
  if [ "$committed" != yes ]; then
    rollback_failed=no
    if [ "$promoted_output" = yes ] && [ -e "$output" ]; then
      rm -rf "$output" || rollback_failed=yes
    fi
    if [ -e "$backup_output" ]; then
      if [ -e "$output" ] || [ -L "$output" ]; then
        rollback_failed=yes
      else
        mv -n "$backup_output" "$output"
        [ -e "$backup_output" ] && rollback_failed=yes
      fi
    fi
    if [ "$promoted_marker" = yes ] && { [ -e "$marker" ] || [ -L "$marker" ]; }; then
      rm -f "$marker" || rollback_failed=yes
    fi
    if [ -e "$backup_marker" ]; then
      if [ -e "$marker" ] || [ -L "$marker" ]; then
        rollback_failed=yes
      else
        mv -n "$backup_marker" "$marker"
        [ -e "$backup_marker" ] && rollback_failed=yes
      fi
    fi
    if [ "$rollback_failed" = yes ]; then
      preserve_stage=yes
      printf 'could not fully restore the previous demo-site output; recovery files retained at %s\n' "$stage_root" >&2
    fi
  fi
  if [ "$preserve_stage" != yes ]; then
    rm -rf "$stage_root"
  fi
  exit "$status"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

mkdir "$candidate"
if "$AKIBIYORI" build-showcase \
  --manifest "$SHOWCASE_MANIFEST" \
  --output "$candidate" \
  --base-path "$base_path" \
  --cobalt "$COBALT" \
  --pagefind "$PAGEFIND" \
  --showcase-expected-sites "$expected_sites"; then
  :
else
  build_status=$?
  exit "$build_status"
fi
[ -d "$candidate/site" ] && [ ! -L "$candidate/site" ] || {
  printf 'composed site output is missing or unsafe: %s\n' "$candidate/site" >&2
  exit 1
}
if find "$candidate/site" -type l -print -quit | grep -q .; then
  printf 'composed site contains a symlink: %s\n' "$candidate/site" >&2
  exit 1
fi
printf '%s\n' "$marker_value" > "$candidate_marker"

if [ "$had_output" = yes ]; then
  [ -d "$output" ] && [ ! -L "$output" ] && marker_matches "$marker" "$marker_value" || {
    printf 'owned output changed during build; refusing replacement: %s\n' "$output" >&2
    exit 1
  }
elif [ -e "$output" ] || [ -L "$output" ]; then
  printf 'output appeared during build; refusing replacement: %s\n' "$output" >&2
  exit 1
fi
if [ "$had_marker" = yes ]; then
  marker_matches "$marker" "$marker_value" || {
    printf 'owned marker changed during build; refusing replacement: %s\n' "$marker" >&2
    exit 1
  }
elif [ -e "$marker" ] || [ -L "$marker" ]; then
  printf 'marker appeared during build; refusing replacement: %s\n' "$marker" >&2
  exit 1
fi

if [ "$had_output" = yes ]; then
  mv -n "$output" "$backup_output"
  [ ! -e "$output" ] && [ -e "$backup_output" ] || {
    printf 'could not move owned output into the private staging area\n' >&2
    exit 1
  }
fi
if [ "$had_marker" = yes ]; then
  mv -n "$marker" "$backup_marker"
  [ ! -e "$marker" ] && [ -e "$backup_marker" ] || {
    printf 'could not move owned marker into the private staging area\n' >&2
    exit 1
  }
fi
if [ -e "$output" ] || [ -L "$output" ] || [ -e "$marker" ] || [ -L "$marker" ]; then
  printf 'final output path changed during promotion; refusing replacement\n' >&2
  exit 1
fi
mv -n "$candidate" "$output"
[ ! -e "$candidate" ] && [ -d "$output" ] || {
  printf 'could not promote staged output without replacement\n' >&2
  exit 1
}
promoted_output=yes
mv -n "$candidate_marker" "$marker"
[ ! -e "$candidate_marker" ] && [ -f "$marker" ] || {
  printf 'could not promote staged ownership marker without replacement\n' >&2
  exit 1
}
promoted_marker=yes
committed=yes
printf 'assembled native site: %s\n' "$output/site"
