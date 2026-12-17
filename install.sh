#!/bin/sh
# Installs diptych-core from its latest release, or updates it:
#
#   curl -fsSL https://raw.githubusercontent.com/Anfractus/diptych-core/main/install.sh | sh
#
# It downloads the program for this computer, checks it against the release's
# SHA256SUMS and puts it in ~/.local/bin. Set DIPTYCH_CORE_INSTALL_DIR to
# install it elsewhere.
#
# To uninstall, run `diptych-core server stop --all` (it ends your terminals)
# and delete the program.

set -eu

fail() {
    echo "error: $*" >&2
    exit 1
}

# fetch URL FILE
fetch() {
    if command -v curl >/dev/null 2>&1; then
        if [ -n "${DIPTYCH_CORE_LATEST:-}" ]; then
            curl -fsSL -o "$2" "$1"
        else
            curl -fsSL --proto '=https' --tlsv1.2 -o "$2" "$1"
        fi
    elif command -v wget >/dev/null 2>&1; then
        wget -q -O "$2" "$1"
    else
        fail "curl or wget is needed to download diptych-core."
    fi
}

# sha256 FILE
sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{ print $1 }'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{ print $1 }'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$1" | awk '{ print $NF }'
    else
        fail "sha256sum, shasum or openssl is needed to check the download."
    fi
}

main() {
    from="${DIPTYCH_CORE_LATEST:-https://github.com/Anfractus/diptych-core/releases/latest/download}"
    from="${from%/}"

    case "$(uname -s)" in
        Linux) os=unknown-linux-musl ;;
        Darwin) os=apple-darwin ;;
        MINGW* | MSYS* | CYGWIN*) fail "On Windows, install diptych-core with install.ps1." ;;
        *) fail "There is no ready-made diptych-core for $(uname -s). It can be built from source." ;;
    esac
    case "$(uname -m)" in
        x86_64 | amd64) arch=x86_64 ;;
        aarch64 | arm64) arch=aarch64 ;;
        *) fail "There is no ready-made diptych-core for $(uname -m). It can be built from source." ;;
    esac
    # A shell running under Rosetta says x86_64 on an Apple silicon Mac.
    if [ "$os" = apple-darwin ] && [ "$arch" = x86_64 ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" = 1 ]; then
        arch=aarch64
    fi
    asset="diptych-core-$arch-$os"

    dir="${DIPTYCH_CORE_INSTALL_DIR:-$HOME/.local/bin}"
    mkdir -p "$dir"
    target="$dir/diptych-core"
    # Downloaded next to where it goes, so moving it there is one step and a
    # running diptych-core keeps the copy it started from.
    download="$dir/.diptych-core-download.$$"
    sums="$dir/.diptych-core-SHA256SUMS.$$"
    trap 'rm -f "$download" "$sums"' EXIT
    trap 'exit 1' INT TERM

    echo "Downloading diptych-core for $(uname -s) ($arch)..."
    fetch "$from/SHA256SUMS" "$sums" || fail "Could not download diptych-core's latest release."
    expected="$(awk -v name="$asset" '$2 == name || $2 == "*" name { print tolower($1); exit }' "$sums")"
    [ -n "$expected" ] || fail "The latest release has no $asset."
    fetch "$from/$asset" "$download" || fail "Could not download $asset."
    [ "$(sha256 "$download")" = "$expected" ] || fail "The download did not match its checksum. Nothing was installed."
    chmod 755 "$download"

    updated=0
    if [ -e "$target" ]; then updated=1; fi
    mv -f "$download" "$target"

    version="$("$target" --version 2>/dev/null || true)"
    [ -n "$version" ] || fail "diptych-core is in $dir, but it did not start on this computer."

    if [ "$updated" = 1 ]; then
        echo "Updated to $version in $dir."
        echo "Terminals keep running. \`diptych-core server stop\` moves the server to the new version, and they keep running then too."
    else
        echo "Installed $version in $dir."
    fi
    case ":$PATH:" in
        *":$dir:"*)
            [ "$updated" = 1 ] || echo "Run \`diptych-core --help\` to see what it does."
            ;;
        *)
            echo
            echo "$dir is not on your PATH. Add this line to your shell's startup file"
            echo "(~/.zshrc, ~/.bashrc or ~/.profile), then open a new terminal:"
            echo
            echo "    export PATH=\"$dir:\$PATH\""
            ;;
    esac
}

main "$@"
