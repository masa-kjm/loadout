#!/usr/bin/env bash
set -euo pipefail

mode="$1" scenario="$2" fixture="$3" run_id="$4" tag="$5" target="$6" toolchain="$7" current="$8"
work="/work/$run_id"
version='' baseline_version='' filesystem=unknown result=initialization_failed
# The Debian runtime provides this file.
# shellcheck disable=SC1091
. /etc/os-release
guest_os="$PRETTY_NAME ($(uname -sr))"
stage=/input
output=/output

publish() {
    local status=$?
    trap - EXIT
    if [[ $status != 0 && $result == success ]]; then result=assertion_failed; fi
    case "$result" in success) status=0 ;; assertion_failed) status=1 ;; *) status=2 ;; esac
    # Close the guest's log descriptors before publishing the terminal result.
    exec 1>&3 2>&4
    jq -n --arg id "$run_id" --arg scenario "$scenario" --arg mode "$mode" \
        --arg version "$version" --arg tag "$tag" --arg baseline "$baseline_version" \
        --arg os "$guest_os" --arg fs "$filesystem" --arg target "$target" --arg toolchain "$toolchain" \
        --arg workspace "$work" --arg result "$result" '
        {format_version:1, run_id:$id, scenario:$scenario, mode:$mode, binary_version:$version,
         requested_tag:$tag, baseline_version:$baseline, guest_os:$os, filesystem:$fs,
         target:$target, toolchain:$toolchain, workspace:$workspace, result:$result}' \
         > "$output/result.tmp" && mv -- "$output/result.tmp" "$output/result.json" || exit 2
    exit "$status"
}
exec 3>&1 4>&2
trap publish EXIT
exec > "$output/stdout.log" 2> "$output/stderr.log"

abort() { echo "$*" >&2; exit 1; }

set_guest_paths() {
    local root="$1"
    mkdir -p -- "$root/home" "$root/state" "$root/runtime"
    export HOME="$root/home" XDG_CONFIG_HOME="$root/runtime" XDG_STATE_HOME="$root/state"
}

new_case() {
    local root="$work/case-$1"
    set_guest_paths "$root"
    cp -R -- "$work/fixture" "$root/config"
    export LOADOUT_E2E_CONFIG="$root/config/config.yaml"
    config="$LOADOUT_E2E_CONFIG"
    target_path="$HOME/.gitconfig"
    source_path="$root/config/stores/dotfiles/gitconfig"
    state_file="$XDG_STATE_HOME/loadout/state.json"
}

mkdir "$work"
cp -R -- "$stage/." "$work/"
export PATH="$work/bin:$PATH"
export TMPDIR="$work/scratch"
mkdir "$TMPDIR"
export LOADOUT_E2E_ROOT="$work" LOADOUT_E2E_IMPORTS="$work/imports"
cd "$work"
filesystem="$(findmnt -n -o FSTYPE --target "$work")"
set_guest_paths "$work/setup"
version="$(loadout --version)"
[[ $version =~ ^loadout\ ([0-9]+\.[0-9]+\.[0-9]+)$ ]] || abort "Unexpected version output: $version"
[[ -z $tag || $version == "loadout ${tag#v}" ]] || abort "Version mismatch: requested $tag, got $version"
binary_version="${BASH_REMATCH[1]}"
if [[ $fixture == auto ]]; then
    if [[ $binary_version == 0.10.4 || $scenario == migration ]]; then fixture=schema7; else fixture=current; fi
fi
if [[ $scenario == migration ]]; then
    [[ $binary_version == "$current" && $fixture == schema7 ]] || abort "Migration requires the current executable and schema7"
    baseline_version="$(baseline --version)"
    [[ $baseline_version == 'loadout 0.10.4' ]] || abort "Unsupported migration baseline: $baseline_version"
elif [[ $mode == auto && $scenario != imports ]]; then
    case "$fixture:$binary_version" in
        "current:$current"|schema7:0.10.4) ;;
        *) abort "Unsupported scenario fixture/version: $scenario/$fixture/$binary_version" ;;
    esac
fi
report=4
if [[ $fixture == schema7 ]]; then
    cp -- schema7.yaml fixture/profiles/workstation.yaml
    report=1
fi


if [[ $mode == manual ]]; then
    new_case manual
    {
        echo "$version"
        echo "Workspace: $work"
        echo "Configuration: $config"
        echo "Home: $HOME"
        echo "Runtime: $XDG_CONFIG_HOME"
        echo "State: $XDG_STATE_HOME"
        echo "Store: $(dirname -- "$source_path")"
        echo "Imports: $LOADOUT_E2E_IMPORTS"
    } | tee /dev/fd/3
    # Preserve the terminal for shell I/O and capture automatic-mode command logs separately.
    bash --noprofile --norc -i >&3 2>&4
    result=success
    exit 0
fi

run() {
    local expected="$1"; shift
    local status=0
    printf 'Command:' >&2
    printf ' %q' "$@" >&2
    printf '\n' >&2
    "$@" > "$work/command.out" || status=$?
    cat "$work/command.out"
    [[ $status == "$expected" ]] || abort "Expected exit $expected, got $status"
}
check() {
    jq -e --argjson report "$report" --arg source "$source_path" --arg target "$target_path" \
        "$1" "$work/command.out" >/dev/null || abort "JSON assertion failed: $1"
}
snapshot() {
    local entry digest
    find -P "$@" -print0 | LC_ALL=C sort -z |
        while IFS= read -r -d '' entry; do
            if [[ -L $entry ]]; then
                printf 'link\0%s\0' "$entry"
                readlink -z -- "$entry"
            elif [[ -d $entry ]]; then
                printf 'dir\0%s\0' "$entry"
            elif [[ -f $entry ]]; then
                digest="$(sha256sum < "$entry")"
                printf 'file\0%s\0%s\0' "$entry" "${digest%% *}"
            else
                abort "Unsupported fixture entry: $entry"
            fi
        done > "$work/$snapshot_file"
}
snapshot_case() {
    snapshot_file="$1"
    snapshot "$HOME" "$XDG_CONFIG_HOME" "$XDG_STATE_HOME" "${config%/*}"
}
unchanged() {
    snapshot_case after
    cmp -- "$work/before" "$work/after" || abort 'Unexpected filesystem or state mutation'
}
assert_known() {
    [[ -L $target_path && $(readlink -- "$target_path") == "$source_path" ]] || abort 'Expected a file symlink to the fixture source'
    run 0 loadout resource list --known --format json
    # shellcheck disable=SC2016
    check '.format_version == $report and .view == "known" and (.resources | length == 1)
        and (.resources[0] | .resource_id == "workstation/git-config" and .kind == "file_link"
        and .target_path.display == $target and .source_path.display == $source and .link_target.display == $source)'
    jq -e '.active_operation == null and (.resources | length == 1)' "$state_file" >/dev/null
}
assert_plan() {
    local action="$1"
    check ".format_version == \$report and .executable and (.diagnostics | length == 0)
        and (.actions | length == 1) and (.actions[0].kind == \"$action\")"
}
apply() { run 0 loadout apply --config "$config" --yes; }

run_case() {
    local test="$1" observation expected marker
    printf '\n== %s ==\n' "$test"
    new_case "$test"
    case "$test" in
        validate)
            # A non-directory ancestor makes this target impossible to inspect safely.
            printf 'occupied' > "$HOME/parent"
            sed -i 's|~/.gitconfig|~/parent/target|' "${config%/*}/profiles/workstation.yaml"
            snapshot_case before
            run 0 loadout validate --config "$config"
            unchanged ;;
        plan)
            snapshot_case before
            run 0 loadout plan --config "$config" --format json
            assert_plan create_link
            unchanged ;;
        apply) apply; assert_known ;;
        apply-again)
            apply
            snapshot_case before
            run 0 loadout plan --config "$config" --format json
            assert_plan noop
            apply
            assert_known
            unchanged ;;
        diff-*)
            apply
            observation="${test#diff-}"
            expected="$observation"
            if [[ $observation != expected_link ]]; then
                rm -- "$target_path"
                case "$observation" in
                    other_link) ln -s -- "$source_path.wrong" "$target_path" ;;
                    other_entry) printf 'different' > "$target_path" ;;
                    missing) ;;
                esac
            fi
            snapshot_case before
            run 0 loadout diff --format json
            check ".format_version == \$report and (.resources | length == 1)
                and (.resources[0].observations[0] | .comparison == \"known_to_actual\" and .result.status == \"$expected\")"
            unchanged ;;
        dry-run)
            snapshot_case before
            run 0 loadout apply --config "$config" --dry-run
            grep -qE '^create_link workstation/git-config:' "$work/command.out"
            unchanged ;;
        blocked-*)
            if [[ $test == blocked-unmanaged-target ]]; then
                printf 'unmanaged' > "$target_path"
                expected=other_entry
            else
                mkdir "$work/outside"
                ln -s -- "$work/outside" "$HOME/parent"
                sed -i 's|~/.gitconfig|~/parent/target|' "${config%/*}/profiles/workstation.yaml"
                expected=unsafe_path
            fi
            snapshot_case before
            run 2 loadout plan --config "$config" --format json
            check ".format_version == \$report and (.executable | not)
                and any(.diagnostics[]; .kind == \"unexpected_target\" and .observation.status == \"$expected\")"
            unchanged
            if [[ $test == blocked-unsafe-parent ]]; then
                [[ -z $(find "$work/outside" -mindepth 1 -print -quit) ]] || abort 'Unsafe parent was followed'
            fi ;;
        imports)
            [[ -n $(find "$work/imports" -mindepth 1 -print -quit) ]] || abort 'Import scenario requires at least one import'
            diff -r -- "$stage/imports" "$work/imports"
            # Rename the copy, then compare its contents with the still-staged inputs.
            mv -- "$work/imports" "$work/edited-imports"
            diff -r -- "$stage/imports" "$work/edited-imports"
            marker="$(mktemp "$work/edited-imports/.loadout-edit.XXXXXXXX")"
            printf 'edited inside guest\n' > "$marker"
            [[ ! -e "$stage/imports/${marker##*/}" ]] || abort 'Guest edit changed staging' ;;
        migration)
            run 0 baseline apply --config "$config" --yes
            jq -e '.schema_version == 7 and (.resources | length == 1) and .active_operation == null' "$state_file" > /dev/null
            jq -S '.resources' "$state_file" > "$work/known-before"
            snapshot_file=before
            snapshot "$HOME" "${config%/*}/stores"
            run 0 loadout migrate --config "$config" --to-schema 10 --yes
            grep -Fx 'schema_version: 10' "${config%/*}/profiles/workstation.yaml"
            jq -e '.schema_version == 10 and .active_operation == null' "$state_file" > /dev/null
            jq -S '.resources' "$state_file" > "$work/known-after"
            cmp -- "$work/known-before" "$work/known-after"
            report=4
            assert_known
            run 0 loadout plan --config "$config" --format json
            assert_plan noop
            snapshot_file=after
            snapshot "$HOME" "${config%/*}/stores"
            cmp -- "$work/before" "$work/after" ;;
    esac
}

result=success
case "$scenario" in
    all)
        for test in validate plan apply apply-again diff-expected_link diff-missing diff-other_link diff-other_entry \
            dry-run blocked-unmanaged-target blocked-unsafe-parent; do
            run_case "$test"
        done
        if [[ -n $(find "$work/imports" -mindepth 1 -print -quit) ]]; then run_case imports; fi ;;
    diff)
        for observation in expected_link missing other_link other_entry; do run_case "diff-$observation"; done ;;
    *) run_case "$scenario" ;;
esac
