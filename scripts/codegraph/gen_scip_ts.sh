#!/usr/bin/env sh
# Generate a compiler-verified `.scip/index.scip` for a TypeScript/JavaScript repo
# using Bun (`bun x @sourcegraph/scip-typescript`) by default, falling back to `npx`
# only when `bun` is not installed. `rulite-codegraph` auto-discovers `.scip/*.scip`
# via `ingest_auto::discover_scip_files`.
set -eu

target="."
output=""
dry_run=0
low_memory=0
infer_tsconfig=0
force_bun=0
extra_args=""

usage() {
  cat <<'EOF'
Usage: gen_scip_ts.sh [OPTIONS] [REPO_DIR]

Options:
  --output PATH      Output .scip path (default: <REPO_DIR>/.scip/index.scip)
  --bun              Force Bun runtime (`bun x --bun`) even when Node is installed (0 Node, lower RSS)
  --low-memory       Pass --no-global-caches to cut peak RAM on large repos
  --infer-tsconfig   Allow indexing JS repos without tsconfig.json/jsconfig.json
  --dry-run          Print the resolved command without executing it
  -h, --help         Show this help
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --output)
      [ "$#" -ge 2 ] || { echo "error: --output requires a path" >&2; exit 2; }
      output="$2"
      shift 2
      ;;
    --low-memory)
      low_memory=1
      shift
      ;;
    --bun)
      force_bun=1
      shift
      ;;
    --infer-tsconfig)
      infer_tsconfig=1
      shift
      ;;
    --dry-run)
      dry_run=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    --)
      shift
      break
      ;;
    -*)
      echo "error: unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
    *)
      target="$1"
      shift
      ;;
  esac
done

[ -d "$target" ] || { echo "error: directory not found: $target" >&2; exit 1; }
target_abs="$(CDPATH= cd -- "$target" && pwd)"

if [ -z "$output" ]; then
  output="$target_abs/.scip/index.scip"
fi

if [ "$infer_tsconfig" -eq 0 ] \
   && [ ! -f "$target_abs/tsconfig.json" ] \
   && [ ! -f "$target_abs/jsconfig.json" ]; then
  echo "error: no tsconfig.json or jsconfig.json in $target_abs (pass --infer-tsconfig for JS-only repos)" >&2
  exit 1
fi

if command -v bun >/dev/null 2>&1; then
  if [ "$force_bun" -eq 1 ] || ! command -v node >/dev/null 2>&1; then
    runner="bun x --bun"
  else
    runner="bun x"
  fi
elif command -v npx >/dev/null 2>&1; then
  if [ "$force_bun" -eq 1 ]; then
    echo "error: --bun specified, but 'bun' was not found on PATH" >&2
    exit 1
  fi
  runner="npx --yes"
else
  echo "error: neither 'bun' nor 'npx' found on PATH" >&2
  exit 1
fi

if [ "$low_memory" -eq 1 ]; then
  extra_args="$extra_args --no-global-caches"
fi
if [ "$infer_tsconfig" -eq 1 ]; then
  extra_args="$extra_args --infer-tsconfig"
fi

out_dir="$(dirname "$output")"
# shellcheck disable=SC2086
if [ "$dry_run" -eq 1 ]; then
  echo "(cd \"$target_abs\" && mkdir -p \"$out_dir\" && $runner @sourcegraph/scip-typescript index --output \"$output\"$extra_args)"
  exit 0
fi

mkdir -p "$out_dir"
cd "$target_abs"
# shellcheck disable=SC2086
exec $runner @sourcegraph/scip-typescript index --output "$output" $extra_args
