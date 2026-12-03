#!/usr/bin/env bash
# Installs grnupkg into ~/.cargo/bin (or $CARGO_INSTALL_ROOT/bin if set).
#
#   ./install.sh               build and install grnupkg
#   ./install.sh --uninstall   remove grnupkg (your downloaded packages in ~/.grnupkg are kept)
#
# Run from a clone, it builds that copy. Run on its own (for example piped from curl),
# it builds the latest version from GitHub.

set -euo pipefail

REPO_URL="https://github.com/Quaziimoto/GRNU.git"
here="$(cd "$(dirname "${BASH_SOURCE[0]:-$0}")" 2>/dev/null && pwd || true)"

if ! command -v cargo >/dev/null 2>&1; then
    echo "grnupkg: cargo was not found. Install Rust first: https://rustup.rs" >&2
    exit 1
fi

if [ "${1:-}" = "--uninstall" ]; then
    cargo uninstall grnupkg
    echo "grnupkg removed. Downloaded packages are still in ~/.grnupkg; delete that folder to remove them too."
    exit 0
fi

if [ -n "$here" ] && [ -f "$here/Cargo.toml" ] && grep -q '^name = "grnupkg"' "$here/Cargo.toml"; then
    echo "grnupkg: installing from $here"
    cargo install --locked --force --path "$here"
else
    echo "grnupkg: installing from $REPO_URL"
    cargo install --locked --force --git "$REPO_URL" grnupkg
fi

bin_dir="${CARGO_INSTALL_ROOT:-${CARGO_HOME:-$HOME/.cargo}}/bin"
echo
if command -v grnupkg >/dev/null 2>&1; then
    echo "grnupkg installed. Try: grnupkg apt search jq"
else
    echo "grnupkg installed to $bin_dir, but that folder is not on your PATH."
    echo "Add this line to your ~/.bashrc (or your shell's equivalent), then open a new terminal:"
    echo "  export PATH=\"$bin_dir:\$PATH\""
fi
