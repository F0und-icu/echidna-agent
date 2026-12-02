#!/usr/bin/env bash
set -Eeuo pipefail

HARNESS_REPO='https://github.com/F0und-icu/echidna-agent.git'
WEB_REPO='https://github.com/F0und-icu/echidna-web.git'
WEB_MAIN='dist/server/main.js'

usage() {
  cat <<'EOF'
Usage: install-workbench.sh [--prefix DIR] [--bin-dir DIR]
                            [--harness-ref REF] [--web-ref REF] [--help]

Build and install the Echidna Harness and Web from source. Refs may be branch,
tag, or commit names; defaults are main. Requires git, cargo, rustc, cc,
Node.js >=22.16, and npm. Git uses credentials already configured on this
machine when a repository requires them.
EOF
}

fail() {
  printf 'install-workbench: %s\n' "$*" >&2
  exit 1
}

prefix=''
bin_dir=''
harness_ref='main'
web_ref='main'

while (($#)); do
  case "$1" in
    --help|-h)
      usage
      exit 0
      ;;
    --prefix|--bin-dir|--harness-ref|--web-ref)
      (($# >= 2)) || fail "missing value for $1"
      [[ -n "$2" ]] || fail "$1 must not be empty"
      case "$1" in
        --prefix) prefix=$2 ;;
        --bin-dir) bin_dir=$2 ;;
        --harness-ref) harness_ref=$2 ;;
        --web-ref) web_ref=$2 ;;
      esac
      shift 2
      ;;
    *) fail "unknown option: $1" ;;
  esac
done

if [[ -z "$prefix" ]]; then
  [[ -n "${HOME:-}" ]] || fail 'HOME is required when --prefix is omitted'
  prefix="${XDG_DATA_HOME:-$HOME/.local/share}/echidna-workbench"
fi
if [[ -z "$bin_dir" ]]; then
  [[ -n "${HOME:-}" ]] || fail 'HOME is required when --bin-dir is omitted'
  bin_dir="$HOME/.local/bin"
fi

platform=$(uname -s) || fail 'could not determine the operating system'
case "$platform" in
  Darwin|Linux) ;;
  *) fail "unsupported operating system: $platform (source installer supports macOS and Linux)" ;;
esac

missing=''
for tool in git cargo rustc cc node npm; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    missing+=" $tool"
  fi
done
if [[ -n "$missing" ]]; then
  fail "missing required tools:${missing}"
fi

node_version=$(node --version) || fail 'could not read Node.js version'
if [[ ! "$node_version" =~ ^v([0-9]+)\.([0-9]+)\.([0-9]+)([-+].*)?$ ]]; then
  fail "unrecognized Node.js version: $node_version"
fi
node_major=${BASH_REMATCH[1]}
node_minor=${BASH_REMATCH[2]}
if ((node_major < 22 || (node_major == 22 && node_minor < 16))); then
  fail "Node.js >=22.16 is required; found $node_version"
fi

node_bin=$(node -p 'process.execPath') || fail 'could not resolve the Node.js executable path'
[[ "$node_bin" == /* ]] || fail 'Node.js did not report an absolute executable path'

validate_ref() {
  local name=$1 ref=$2
  [[ -n "$ref" ]] || fail "$name must not be empty"
  [[ "$ref" != -* ]] || fail "$name must be a branch, tag, or commit, not an option"
  if git check-ref-format --branch "$ref" >/dev/null 2>&1 || \
     git check-ref-format "refs/tags/$ref" >/dev/null 2>&1 || \
     [[ "$ref" =~ ^[[:xdigit:]]{7,64}$ ]]; then
    return
  fi
  fail "invalid $name: $ref"
}

validate_ref '--harness-ref' "$harness_ref"
validate_ref '--web-ref' "$web_ref"

mkdir -p -- "$prefix" "$bin_dir"
prefix=$(cd -P -- "$prefix" && pwd -P)
bin_dir=$(cd -P -- "$bin_dir" && pwd -P)

lock_dir="$prefix/.install.lock"
mkdir "$lock_dir" || fail "could not acquire installation lock: $lock_dir; another installation may be active"
temp_dir=''
stage_dir=''
release_dir=''
created_release=0
current_temp=''
created_cli_link=0
created_web_link=0
current_switched=0

cleanup() {
  local status=$? cleanup_status=0
  trap - EXIT
  # A signal can arrive after rename publishes current but before the shell records it.
  if ((created_release)) && [[ -L "$prefix/current" ]] &&
     [[ "$(readlink "$prefix/current")" == "releases/${release_dir##*/}" ]]; then
    current_switched=1
  fi
  if [[ -n "$temp_dir" && -d "$temp_dir" ]]; then
    rm -rf "$temp_dir" || cleanup_status=$?
  fi
  if [[ -n "$current_temp" && -L "$current_temp" ]]; then
    rm -f "$current_temp" || cleanup_status=$?
  fi
  if ((current_switched == 0)); then
    if ((created_cli_link)) && [[ -L "$bin_dir/echidna" ]]; then
      if [[ "$(readlink "$bin_dir/echidna")" == "$prefix/current/bin/echidna" ]]; then
        rm -f "$bin_dir/echidna" || cleanup_status=$?
      fi
    fi
    if ((created_web_link)) && [[ -L "$bin_dir/echidna-web" ]]; then
      if [[ "$(readlink "$bin_dir/echidna-web")" == "$prefix/current/bin/echidna-web" ]]; then
        rm -f "$bin_dir/echidna-web" || cleanup_status=$?
      fi
    fi
    if [[ -n "$stage_dir" && -d "$stage_dir" ]]; then
      rm -rf "$stage_dir" || cleanup_status=$?
    fi
    if ((created_release)) && [[ -n "$release_dir" && -d "$release_dir" ]]; then
      rm -rf "$release_dir" || cleanup_status=$?
    fi
  fi
  rmdir "$lock_dir" || cleanup_status=$?
  if ((status == 0 && cleanup_status != 0)); then
    status=$cleanup_status
  fi
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

check_owned_path() {
  local path=$1 expected=$2
  if [[ -L "$path" ]]; then
    [[ "$(readlink "$path")" == "$expected" ]] || fail "refusing to replace unrelated symlink: $path"
  elif [[ -e "$path" ]]; then
    fail "refusing to replace unrelated file: $path"
  fi
}

if [[ -L "$prefix/current" ]]; then
  current_target=$(readlink "$prefix/current")
  [[ "$current_target" =~ ^releases/[[:xdigit:]]{40,64}-[[:xdigit:]]{40,64}-[[:alnum:]]+$ ]] || \
    fail "refusing to replace unrecognized current symlink: $prefix/current"
  [[ -d "$prefix/$current_target" ]] || fail "current release is missing: $prefix/$current_target"
elif [[ -e "$prefix/current" ]]; then
  fail "refusing to replace non-symlink current path: $prefix/current"
fi

check_owned_path "$bin_dir/echidna" "$prefix/current/bin/echidna"
check_owned_path "$bin_dir/echidna-web" "$prefix/current/bin/echidna-web"

mkdir -p -- "$prefix/releases" "$prefix/cache/cargo-target"
temp_dir=$(mktemp -d "${TMPDIR:-/tmp}/echidna-workbench.XXXXXX") || fail 'could not create a temporary build directory'
stage_dir=$(mktemp -d "$prefix/releases/.stage.XXXXXX") || fail 'could not create an installation stage directory'
stage_suffix=${stage_dir##*.stage.}

git clone --depth 1 "$HARNESS_REPO" "$temp_dir/harness"
git clone --depth 1 "$WEB_REPO" "$temp_dir/web"

git -C "$temp_dir/harness" fetch --depth 1 origin "$harness_ref"
git -C "$temp_dir/harness" checkout --detach FETCH_HEAD
harness_commit=$(git -C "$temp_dir/harness" rev-parse --verify 'HEAD^{commit}')

git -C "$temp_dir/web" fetch --depth 1 origin "$web_ref"
git -C "$temp_dir/web" checkout --detach FETCH_HEAD
web_commit=$(git -C "$temp_dir/web" rev-parse --verify 'HEAD^{commit}')

rust_info=$(cd "$temp_dir/harness" && rustc -vV) || fail 'could not read rustc version for the Harness checkout'
rust_host=$(printf '%s\n' "$rust_info" | sed -n 's/^host: //p')
[[ -n "$rust_host" ]] || fail 'rustc -vV did not report a host target'
(
  cd "$temp_dir/harness"
  CARGO_TARGET_DIR="$prefix/cache/cargo-target" cargo build --locked --release --target "$rust_host"
)
built_binary="$prefix/cache/cargo-target/$rust_host/release/echidna"
[[ -x "$built_binary" ]] || fail "Cargo did not produce the expected binary: $built_binary"

npm --prefix "$temp_dir/web" ci
npm --prefix "$temp_dir/web" run build
npm --prefix "$temp_dir/web" prune --omit=dev

mkdir -p "$stage_dir/bin" "$stage_dir/web"
cp "$built_binary" "$stage_dir/bin/echidna"
for item in dist public assets package.json package-lock.json node_modules; do
  [[ -e "$temp_dir/web/$item" ]] || fail "Web runtime output is missing: $item"
  cp -R "$temp_dir/web/$item" "$stage_dir/web/"
done

"$stage_dir/bin/echidna" --version
"$node_bin" "$stage_dir/web/$WEB_MAIN" --help
(cd "$stage_dir/web" && "$node_bin" --input-type=module -e 'import koffi from "koffi"; import {DatabaseSync} from "node:sqlite"; koffi.load(null); new DatabaseSync(":memory:").close();')

harness_version=$("$stage_dir/bin/echidna" --version)
release_dir="$prefix/releases/${harness_commit}-${web_commit}-${stage_suffix}"
"$node_bin" - "$stage_dir/receipt.json" "$harness_commit" "$harness_version" "$web_commit" "$node_version" "$platform" "$rust_host" <<'NODE'
const fs = require('node:fs');
const [file, harnessCommit, harnessVersion, webCommit, nodeVersion, platform, host] = process.argv.slice(2);
const receipt = {
  receipt_version: 1,
  harness_commit: harnessCommit,
  harness_version: harnessVersion,
  web_commit: webCommit,
  node_version: nodeVersion,
  platform,
  rust_host: host,
};
fs.writeFileSync(file, JSON.stringify(receipt, null, 2) + '\n');
NODE

printf -v quoted_node '%q' "$node_bin"
printf -v quoted_release '%q' "$release_dir"
{
  printf '#!/usr/bin/env bash\nset -Eeuo pipefail\n'
  printf 'node_bin=%s\nrelease_dir=%s\n' "$quoted_node" "$quoted_release"
  cat <<'LAUNCHER'
if (($# == 0)); then set -- --help; fi
export ECHIDNA_BIN="$release_dir/bin/echidna"
exec "$node_bin" "$release_dir/web/dist/server/main.js" "$@"
LAUNCHER
} > "$stage_dir/bin/echidna-web"
chmod 0755 "$stage_dir/bin/echidna-web"

rm -rf "$temp_dir"
temp_dir=''

if [[ ! -e "$bin_dir/echidna" && ! -L "$bin_dir/echidna" ]]; then
  ln -s "$prefix/current/bin/echidna" "$bin_dir/echidna"
  created_cli_link=1
fi
if [[ ! -e "$bin_dir/echidna-web" && ! -L "$bin_dir/echidna-web" ]]; then
  ln -s "$prefix/current/bin/echidna-web" "$bin_dir/echidna-web"
  created_web_link=1
fi

[[ ! -e "$release_dir" && ! -L "$release_dir" ]] || fail "release path already exists: $release_dir"
mv "$stage_dir" "$release_dir"
stage_dir=''
created_release=1

current_temp="$prefix/.current.$stage_suffix"
ln -s "releases/${release_dir##*/}" "$current_temp"
"$node_bin" - "$current_temp" "$prefix/current" <<'NODE'
const fs = require('node:fs');
fs.renameSync(process.argv[2], process.argv[3]);
NODE
current_switched=1
current_temp=''

printf 'Installed Harness %s and Web %s\n' "$harness_commit" "$web_commit"
printf 'Current release: %s\n' "$release_dir"
printf 'Launch an existing project: %q --project /path/to/project --config /path/to/provider.toml\n' "$bin_dir/echidna-web"
printf 'Offline demo: %q --demo\n' "$bin_dir/echidna-web"
printf 'Add %s to PATH to use echidna and echidna-web by name.\n' "$bin_dir"
