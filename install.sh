#!/usr/bin/env bash
# install.sh — install the pre-built kaya CLI binary on macOS or Linux.
#
# Downloads the latest (or pinned) GitHub release, verifies the
# sha256 checksum against a sidecar file, and installs the `kaya`
# binary to ~/.local/bin (or $YUNHOU_INSTALL_DIR). No compilation,
# no Rust toolchain required.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/yhai-dev/kaya-ai-terminal/main/install.sh | sh
#   curl ... | sh -s -- --version v1.0.4
#   curl ... | sh -s -- --install-dir /usr/local/bin
#
# Env vars (CLI flags take precedence):
#   YUNHOU_VERSION       — pin a specific tag (default: latest GitHub release)
#   YUNHOU_INSTALL_DIR   — install location (default: $HOME/.local/bin)
#   YUNHOU_REPO          — override source repo (default: yhai-dev/kaya-ai-terminal)
#
# Supported targets: macOS (x86_64 / aarch64), Linux (x86_64 / aarch64).
set -euo pipefail

# ---- Defaults & arg parsing -----------------------------------------------

REPO="${YUNHOU_REPO:-yhai-dev/kaya-ai-terminal}"
VERSION="${YUNHOU_VERSION:-}"
INSTALL_DIR="${YUNHOU_INSTALL_DIR:-$HOME/.local/bin}"
BINARY_NAME="kaya"
GITHUB_API="https://api.github.com"

usage() {
    sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'
    exit "${1:-0}"
}

while [ $# -gt 0 ]; do
    case "$1" in
        --version)    VERSION="$2";     shift 2 ;;
        --install-dir) INSTALL_DIR="$2"; shift 2 ;;
        --repo)       REPO="$2";         shift 2 ;;
        -h|--help)    usage 0 ;;
        *) printf 'install.sh: unknown argument: %s\n' "$1" >&2; usage 64 ;;
    esac
done

# ---- Pretty output (auto-disable ANSI when not a TTY) ---------------------

if [ -t 1 ]; then
    info() { printf '\033[1;34m[install]\033[0m %s\n' "$*"; }
    warn() { printf '\033[1;33m[install]\033[0m %s\n' "$*" >&2; }
    err()  { printf '\033[1;31m[install]\033[0m %s\n' "$*" >&2; }
else
    info() { printf '[install] %s\n' "$*"; }
    warn() { printf '[install] %s\n' "$*" >&2; }
    err()  { printf '[install] %s\n' "$*" >&2; }
fi

# ---- OS / arch detection --------------------------------------------------
#
# Returns the Rust target triple suffix used in release asset names:
#   x86_64-unknown-linux-gnu, aarch64-unknown-linux-gnu,
#   x86_64-apple-darwin,     aarch64-apple-darwin.
# Apple Silicon reports `arm64` from uname; normalize to `aarch64`.

detect_target() {
    local os arch
    case "$(uname -s)" in
        Linux)  os="unknown-linux-gnu" ;;
        Darwin) os="apple-darwin" ;;
        *) err "unsupported OS: $(uname -s). Only Linux and macOS are shipped."; exit 1 ;;
    esac
    case "$(uname -m)" in
        x86_64)         arch="x86_64" ;;
        aarch64|arm64)  arch="aarch64" ;;
        *) err "unsupported arch: $(uname -m). Only x86_64 and aarch64 are shipped."; exit 1 ;;
    esac
    printf '%s-%s' "$arch" "$os"
}

# ---- Version resolution ---------------------------------------------------

resolve_version() {
    if [ -n "$VERSION" ]; then
        # Normalize: accept "1.0.3" or "v1.0.3"
        case "$VERSION" in
            v*) echo "$VERSION" ;;
            *)  echo "v$VERSION" ;;
        esac
        return
    fi
    # `latest` GitHub release tag (strip surrounding quotes + leading v
    # is preserved — we want the v-prefixed form to match release asset names).
    local tag
    tag=$(curl -fsSL -H 'Accept: application/vnd.github+json' \
        "$GITHUB_API/repos/$REPO/releases/latest" \
        | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n1)
    if [ -z "$tag" ]; then
        err "could not resolve latest release for $REPO."
        err "Set YUNHOU_VERSION (e.g. v1.0.4) and re-run."
        exit 1
    fi
    echo "$tag"
}

# ---- Download + sha256 verify + extract -----------------------------------

download_and_verify() {
    local version="$1" target="$2" tmpdir="$3"
    local archive="${BINARY_NAME}-${version}-${target}.tar.gz"
    local base_url="https://github.com/$REPO/releases/download/$version"
    local archive_url="$base_url/$archive"
    local sha_url="$base_url/$archive.sha256"

    info "downloading $archive_url"
    if ! curl -fsSL --retry 3 --retry-delay 2 \
            -o "$tmpdir/$archive" "$archive_url"; then
        err "download failed."
        err "  URL:   $archive_url"
        # 裸 CLI 二进制（kaya-{v}-{target}.tar.gz）的发布已随 release.yml
        # 暂停（.github/workflows-disabled/，2026-07-08）。活跃发布只产出
        # macOS 桌面版 kaya-{VERSION}-macos-universal.{app.tar.gz,dmg}。
        # 注意：**私有仓库**下匿名 releases/download 一律 404，下面的探针
        # 不会命中——诊断只对 public 仓库（或 fork 后 public）有效；
        # 私有仓库用户直接走 cargo install。
        if curl -fsSI --retry 1 -o /dev/null \
                "https://github.com/$REPO/releases/download/$version/kaya-$version-macos-universal.app.tar.gz"; then
            err "  该版本只有 macOS 桌面版（.app/.dmg），无 CLI 裸二进制。"
            err "  桌面版安装：下载 kaya-$version-macos-universal.dmg 并拖入 /Applications，"
            err "  或解压 kaya-$version-macos-universal.app.tar.gz 后放入 /Applications。"
            err "  CLI (headless)：cargo install --path crates/kaya-cli（本仓库）。"
        else
            err "  Check that version '$version' has a build for target '$target':"
            err "    https://github.com/$REPO/releases/tag/$version"
            err "  （私有仓库：匿名请求资产一律 404，请改用 cargo install。）"
        fi
        exit 1
    fi

    info "fetching sha256"
    local sha_file="$tmpdir/$archive.sha256"
    # Capture curl exit code + HTTP status so the error message tells the
    # user whether the sidecar is genuinely 404 vs. transiently unreachable.
    # Important: do NOT pass -f (--fail). With -f, curl exits 22 on 4xx AND
    # suppresses the body — combined with `-o` the http_code capture becomes
    # empty and the diagnostic always shows `<unreachable>`. Without -f,
    # curl writes the body (0 bytes on 404) and we get the real status code.
    # The `local` immediately on entry captures curl's $? before any err()
    # call clobbers it (err is just a printf wrapper that exits 0).
    local http_code="" curl_rc=0
    # --retry 1 (not 3): a missing sidecar is a deterministic 404, not a
    # transient failure — retrying 3× just wastes ~6s of user time. The
    # http_code check below surfaces the failure fast.
    http_code=$(curl -sSL --retry 1 -w '%{http_code}' -o "$sha_file" "$sha_url" 2>/dev/null) || {
        curl_rc=$?
        err "sha256 sidecar not found at $sha_url — refusing to install unverified binary."
        err "(release workflow should produce $archive.sha256 next to every archive.)"
        err "  curl exit: ${curl_rc}  http status: ${http_code:-<unreachable>}"
        err "  Check: https://github.com/$REPO/releases/tag/$version"
        exit 1
    }
    if [ "$http_code" != "200" ]; then
        err "sha256 sidecar not found at $sha_url — refusing to install unverified binary."
        err "(release workflow should produce $archive.sha256 next to every archive.)"
        err "  http status: $http_code (expected 200)"
        err "  Check: https://github.com/$REPO/releases/tag/$version"
        exit 1
    fi
    info "verifying checksum"
    (
        cd "$tmpdir"
        if command -v sha256sum >/dev/null 2>&1; then
            sha256sum -c "$archive.sha256"
        else
            # macOS doesn't ship sha256sum; use BSD `shasum -a 256`.
            expected=$(awk '{print $1}' "$archive.sha256")
            actual=$(shasum -a 256 "$archive" | awk '{print $1}')
            if [ "$expected" != "$actual" ]; then
                err "sha256 mismatch:"
                err "  expected: $expected"
                err "  actual:   $actual"
                exit 1
            fi
            echo "$archive: OK"
        fi
    )

    info "extracting"
    tar -xzf "$tmpdir/$archive" -C "$tmpdir"
}

# ---- Install + post-install -----------------------------------------------

install_binary() {
    local tmpdir="$1"
    local extracted="$tmpdir/$BINARY_NAME"
    if [ ! -x "$extracted" ]; then
        err "expected $extracted to be an executable after extract; aborting."
        err "(release archive must contain '$BINARY_NAME' at its root.)"
        exit 1
    fi
    mkdir -p "$INSTALL_DIR"
    install -m 0755 "$extracted" "$INSTALL_DIR/$BINARY_NAME"

    # macOS Gatekeeper: strip the quarantine xattr so the binary can run
    # without the user having to manually open it from Finder / System
    # Settings the first time. `xattr` exits 1 if the xattr isn't present
    # — that's fine, we don't gate the install on it.
    if [ "$(uname -s)" = "Darwin" ]; then
        xattr -d com.apple.quarantine "$INSTALL_DIR/$BINARY_NAME" 2>/dev/null || true
    fi
}

post_install_warnings() {
    case ":$PATH:" in
        *":$INSTALL_DIR:"*) ;;
        *) warn "$INSTALL_DIR is not on your PATH."
           warn "Add this line to your shell rc (~/.zshrc / ~/.bashrc / ...):"
           warn "    export PATH=\"$INSTALL_DIR:\$PATH\""
           ;;
    esac
}

verify_installation() {
    local installed="$INSTALL_DIR/$BINARY_NAME"
    if [ ! -x "$installed" ]; then
        err "post-install check failed: $installed is not executable."
        exit 1
    fi
    # `kaya --version` exits non-zero on any error, and the version
    # string is stable across releases — a cheap "did the install land
    # a working binary" smoke test.
    local v
    if v=$("$installed" --version 2>&1); then
        info "verified: $v"
    else
        err "post-install check failed: $installed --version exited non-zero."
        exit 1
    fi
}

# Bootstrap the user's config directory + a starter `config.toml` so
# the very  first `kaya` invocation doesn't fail with "no api_key"
# and the user has a commented template to edit. Idempotent: never
# overwrites an existing config (the user's edits always win).
#
# The template is bundled INSIDE the release tarball (see release.yml
# ::Package tarball), not fetched separately — this keeps the install
# path single-download + sha256-verified for both public and private
# repos. Anonymous `curl | sh` against a private fork still works.
install_config_template() {
    local tmpdir="$1"
    # Matches release.yml::Package tarball: the template lives at
    # the same relative path it has in the repo.
    local template_in_tarball="$tmpdir/crates/kaya-cli/config.example.toml"

    if [ ! -f "$template_in_tarball" ]; then
        # Backward-compatible skip: pre-bundle releases (anything cut
        # before this change) don't ship the template. Don't fail the
        # install — the CLI itself bootstraps on first run anyway.
        info "no config template bundled in this release; skipping bootstrap."
        return 0
    fi

    if [ -z "${HOME:-}" ]; then
        warn "HOME is not set; cannot bootstrap config to ~/.kaya/"
        warn "run 'kaya where' to find your config path and copy the template manually."
        return 0
    fi

    local config_dir="$HOME/.kaya"
    local config_path="$config_dir/config.toml"
    mkdir -p "$config_dir"

    if [ -f "$config_path" ]; then
        # Never clobber — the user's edits always win. They can delete
        # the file if they want to re-bootstrap from the template.
        info "config already exists at $config_path (skipping template bootstrap)"
        return 0
    fi

    if cp "$template_in_tarball" "$config_path"; then
        # 0600 because the file holds the api_key (even as a placeholder).
        # Note: subsequent `kaya config set` writes via atomic_write
        # (tmp + rename) which uses the process umask — typically 022,
        # so the file may revert to 0644 once the user fills in a real
        # key. That's a pre-existing CLI concern, separate from this
        # bootstrap path.
        chmod 0600 "$config_path"
        info "bootstrapped config template → $config_path"
        info "edit it, or run 'kaya config set llm.api_key <key>' before first use."
    else
        warn "could not copy template to $config_path"
        warn "run 'kaya where' to find your config path and copy it manually."
    fi
}

# ---- Entry point ----------------------------------------------------------

main() {
    local target version tmpdir
    target=$(detect_target)
    version=$(resolve_version)
    info "installing $BINARY_NAME $version ($target) → $INSTALL_DIR"

    tmpdir=$(mktemp -d)
    # shellcheck disable=SC2064  # we want $tmpdir expanded NOW, not at trap-fire time.
    trap "rm -rf '$tmpdir'" EXIT

    download_and_verify "$version" "$target" "$tmpdir"
    install_binary "$tmpdir"
    install_config_template "$tmpdir"
    post_install_warnings
    verify_installation

    info "done. Next steps:"
    info "  1. Run '\$BINARY_NAME init' for the interactive setup wizard"
    info "     (picks provider / model / base_url / api_key for you)."
    info "     OR run '\$BINARY_NAME config set llm.api_key <your-key>' to skip."
    info "  2. Run '\$BINARY_NAME' to start the interactive REPL."
    info "  (Config template was bootstrapped at \$HOME/.kaya/config.toml.)"
}

main "$@"
