#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
e2e="$(cd -- "$script_dir/../.." && pwd -P)"
repo="$(cd -- "$e2e/../.." && pwd -P)"
stage="$script_dir/stage.py"
mode='' source='' value='' scenario=all fixture=auto baseline='' timeout='' output="${TMPDIR:-/tmp}/loadout-e2e-results"
imports=()

fail() { echo "$*" >&2; exit 2; }
need() { (( $1 >= $2 )) || fail 'Missing option value'; }
while (($#)); do
    case "$1" in
        --mode) need "$#" 2; [[ -z $mode ]] || fail 'Specify one mode'; mode="$2"; shift 2 ;;
        --build|--binary|--release)
            [[ -z $source ]] || fail 'Specify one binary source'
            source="${1#--}"
            shift
            if [[ $source != build ]]; then need "$#" 1; value="$1"; shift; fi ;;
        --scenario) need "$#" 2; scenario="$2"; shift 2 ;;
        --fixture) need "$#" 2; fixture="$2"; shift 2 ;;
        --baseline-binary) need "$#" 2; baseline="$2"; shift 2 ;;
        --output-root) need "$#" 2; output="$2"; shift 2 ;;
        --timeout-seconds) need "$#" 2; timeout="$2"; shift 2 ;;
        --import) need "$#" 3; imports+=("$2" "$3"); shift 3 ;;
        *) fail "Unknown option: $1 (see tests/e2e/README.md)" ;;
    esac
done
[[ $mode == auto || $mode == manual ]] || fail 'Use --mode auto or manual'
[[ -n $source ]] || fail 'Choose --build, --binary, or --release'
case "$scenario" in
    all|validate|plan|apply|apply-again|diff|dry-run|blocked-unmanaged-target|blocked-unsafe-parent|imports|migration) ;;
    *) fail "Unknown scenario: $scenario" ;;
esac
[[ $mode == auto || $scenario == all ]] || fail 'Scenarios require auto mode'
tty=()
if [[ $mode == manual ]]; then
    [[ -t 0 && -t 1 ]] || fail 'Manual mode requires an interactive terminal'
    tty=(-it)
fi
[[ $scenario == migration || -z $baseline ]] || fail 'Baseline binaries are for migration'
case "$fixture" in auto|current|schema7) ;; *) fail "Unknown fixture: $fixture" ;; esac
if [[ -z $timeout ]]; then
    if [[ $mode == auto ]]; then timeout=300; else timeout=0; fi
fi
[[ $timeout =~ ^(0|[1-9][0-9]{0,6})$ ]] || fail 'Invalid timeout'
tag=
if [[ $source == release ]]; then
    [[ $value =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail 'Expected an exact vX.Y.Z tag'
    tag="$value"
fi
if [[ $scenario == migration ]]; then
    [[ $mode == auto && ( $fixture == auto || $fixture == schema7 ) ]] || fail 'Migration requires auto mode and schema7'
fi
for tool in docker python3 jq timeout; do command -v "$tool" >/dev/null || fail "Missing dependency: $tool"; done

temp_parent="$(cd -- "${TMPDIR:-/tmp}" && pwd -P)" || fail 'Cannot access the staging parent'
output="$(realpath -m -- "$output")" || fail 'Cannot resolve the output root'
python3 "$stage" check-import-roots "$temp_parent" "$output" "${imports[@]}" || exit 2
temp="$(mktemp -d -- "$temp_parent/loadout-e2e.XXXXXXXX")" || fail 'Cannot create temporary staging'
name="loadout-e2e-$(cat /proc/sys/kernel/random/uuid)"
run_id="${name#loadout-e2e-}"
container=''
remove_container() {
    local owned
    # The per-run label lets cleanup recover an ID even if create was interrupted.
    owned="$(docker ps -aq --filter "name=^/$container$" --filter "label=loadout.e2e.run=$run_id")" || return 1
    if [[ -n $owned ]]; then docker rm -f "$owned" >/dev/null || return 1; fi
    container=''
}
# shellcheck disable=SC2329
cleanup() {
    if [[ -n $container ]] && ! remove_container; then
        echo "Could not remove container $container. Preserved staging at $temp." >&2
        exit 2
    fi
    rm -rf -- "$temp"
}
trap cleanup EXIT
trap 'exit 3' INT TERM HUP
trap 'echo "Runner failed (line $LINENO)" >&2; exit 2' ERR
input="$temp/input"
bind_mount() {
    # Docker parses --mount values as CSV.
    local escaped="${1//\"/\"\"}"
    printf 'type=bind,"source=%s",target=%s%s' "$escaped" "$2" "${3:-}"
}
mkdir -p "$input/bin" "$input/imports"
python3 "$stage" imports "$input/imports" "${imports[@]}"
python3 "$stage" copy "$repo/tests/fixtures/config/valid" "$input/fixture"
cp -- "$e2e/fixtures/schema7/workstation.yaml" "$input/schema7.yaml"
cp -- "$script_dir/run-scenario.sh" "$input/"

case "$(docker info --format '{{.Architecture}}')" in
    x86_64|amd64) arch=x86_64; platform=linux/amd64 ;;
    aarch64|arm64) arch=aarch64; platform=linux/arm64 ;;
    *) fail 'Unsupported Linux guest architecture' ;;
esac
target="$arch-unknown-linux-gnu"
toolchain=
current="$(sed -n 's/^version = "\([^"]*\)"$/\1/p' "$repo/Cargo.toml")"
download() {
    local requested="$1" dest="$2"
    local stem="loadout-$1-$target" dir
    dir="$(mktemp -d "$temp/release.XXXXXXXX")"
    for asset in "$stem.tar.gz" "$stem.tar.gz.sha256"; do
        curl --fail --silent --show-error --location --connect-timeout 20 --max-time 180 \
            --output "$dir/$asset" "https://github.com/masa-kjm/loadout/releases/download/$requested/$asset" \
            || fail "Could not download official release asset $asset"
    done
    python3 "$stage" release "$dir/$stem.tar.gz" "$stem/loadout" "$dest"
}
case "$source" in
    binary) python3 "$stage" copy "$value" "$input/bin/loadout" file ;;
    release) download "$tag" "$input/bin/loadout" ;;
    build)
        toolchain="$(sed -n 's/^channel = "\([^"]*\)"$/\1/p' "$repo/rust-toolchain.toml")"
        [[ $toolchain =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail 'Expected a pinned Rust toolchain'
        mkdir "$temp/source" "$temp/build"
        for entry in Cargo.toml Cargo.lock rust-toolchain.toml src .cargo; do
            python3 "$stage" copy "$repo/$entry" "$temp/source/$entry"
        done
        container="$name-build"
        docker create --name "$container" --label "loadout.e2e.run=$run_id" \
            --platform "$platform" --user "$(id -u):$(id -g)" \
            --mount "$(bind_mount "$temp/source" /src ,readonly)" \
            --mount "$(bind_mount "$temp/build" /build)" \
            --workdir /src -e CARGO_HOME=/build/cargo -e CARGO_TARGET_DIR=/build/target \
            "rust:$toolchain-trixie" cargo build --release --locked --bin loadout >/dev/null
        docker start -a "$container"
        remove_container
        python3 "$stage" copy "$temp/build/target/release/loadout" "$input/bin/loadout" file
        ;;
esac
python3 "$stage" elf "$input/bin/loadout" "$arch"
if [[ $scenario == migration ]]; then
    if [[ -n $baseline ]]; then
        python3 "$stage" copy "$baseline" "$input/bin/baseline" file
    else
        download v0.10.4 "$input/bin/baseline"
    fi
    python3 "$stage" elf "$input/bin/baseline" "$arch"
fi

image=loadout-e2e-runtime:trixie
docker build --platform "$platform" --tag "$image" - < "$script_dir/Dockerfile"
mkdir -p -- "$output"
output="$(cd -- "$output" && pwd -P)/$name"
mkdir -- "$output"
echo "Output: $output"
container="$name"
docker create "${tty[@]}" --platform "$platform" --name "$container" --label "loadout.e2e.run=$run_id" --network none \
    --user "$(id -u):$(id -g)" --cap-drop ALL --security-opt no-new-privileges \
    --read-only --tmpfs /work:rw,exec,mode=1777 -e LANG=C.UTF-8 \
    --mount "$(bind_mount "$input" /input ,readonly)" \
    --mount "$(bind_mount "$output" /output)" \
    "$image" bash /input/run-scenario.sh "$mode" "$scenario" "$fixture" "$run_id" "$tag" "$target" "$toolchain" "$current" >/dev/null
status=0
# With no limit, keep Docker attached directly so manual mode retains its terminal.
if [[ $timeout == 0 ]]; then
    docker start -ai "$container" || status=$?
else
    timeout --foreground --kill-after=5 "$timeout" docker start -ai "$container" || status=$?
fi
case "$status" in
    124|130|137|143) echo 'Guest interrupted or timed out' >&2; exit 3 ;;
    125|126|127) fail "Docker failed (exit $status)" ;;
esac
[[ -f "$output/result.json" && ! -L "$output/result.json" ]] || { echo 'Guest exited before publishing a result' >&2; exit 3; }
[[ $(stat -c %s -- "$output/result.json") -le 65536 ]] || fail 'Invalid result file length'
for log in stdout stderr; do
    [[ -f "$output/$log.log" && ! -L "$output/$log.log" ]] || fail "Missing or invalid $log log"
done
jq -e -s --arg id "$run_id" --arg scenario "$scenario" --arg mode "$mode" --arg tag "$tag" \
    --arg target "$target" --arg toolchain "$toolchain" --argjson status "$status" \
    -f "$script_dir/result.jq" "$output/result.json" >/dev/null || fail 'Malformed or inconsistent guest result'
exit "$status"
