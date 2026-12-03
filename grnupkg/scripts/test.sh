#!/usr/bin/env bash
# Runs grnupkg's tests on Linux or WSL.
#
#   ./scripts/test.sh            unit tests for apt, dnf and aur, then the CLI tests
#   ./scripts/test.sh --online   also runs update/search/show against the real mirrors,
#                                and installs and runs jq with apt (Linux only)
#
# The online checks use a temporary home folder, so your real ~/.grnupkg is untouched.

set -u
root="$(cd "$(dirname "$0")/.." && pwd)"
online=0
[ "${1:-}" = "--online" ] && online=1
failures=()

step() { # step <name> <command...>
    local name="$1"; shift
    printf '\n\033[36m=== %s ===\033[0m\n' "$name"
    if "$@"; then
        printf '\033[32mok: %s\033[0m\n' "$name"
    else
        printf '\033[31mFAILED: %s\033[0m\n' "$name"
        failures+=("$name")
    fi
}

for backend in apt dnf aur; do
    step "$backend unit tests" cargo test --quiet --manifest-path "$root/third_repos/$backend/Cargo.toml"
done
step "CLI tests" cargo test --quiet --manifest-path "$root/Cargo.toml"

if [ "$online" = 1 ]; then
    cargo build --quiet --manifest-path "$root/Cargo.toml" || exit 1
    exe="$root/target/debug/grnupkg"
    tmp_home="$(mktemp -d)"
    trap 'rm -rf "$tmp_home"' EXIT

    expect() { # expect <text> <grnupkg args...>: run grnupkg, check output contains text
        local want="$1"; shift
        local out
        out="$(HOME="$tmp_home" "$exe" "$@" 2>&1)" || { echo "$out"; return 1; }
        echo "$out" | head -5
        grep -qF -- "$want" <<<"$out" || { echo "output did not contain '$want'"; return 1; }
    }

    step "apt update"      expect "done"         apt update
    step "apt search jq"   expect "jq"           apt search jq
    step "apt show jq"     expect "Package: jq"  apt show jq
    step "dnf update"      expect "done"         dnf update
    step "dnf search htop" expect "htop"         dnf search htop
    step "dnf show htop"   expect "Package: htop" dnf show htop
    step "aur update"      expect "done"         aur update
    step "aur search yay"  expect "yay"          aur search yay
    step "aur show yay"    expect "Package: yay" aur show yay

    if [ "$(uname -s)" = "Linux" ]; then
        step "apt install jq"   expect "installed jq" apt install jq
        step "apt list"         expect "jq"           apt list
        step "apt run jq"       expect "jq-"          apt run jq --version
        step "apt remove jq"    expect "removed jq"   apt remove jq
    fi
fi

echo
if [ "${#failures[@]}" -gt 0 ]; then
    printf '\033[31m%d step(s) failed:\033[0m\n' "${#failures[@]}"
    printf '  - %s\n' "${failures[@]}"
    exit 1
fi
printf '\033[32mAll steps passed.\033[0m\n'
