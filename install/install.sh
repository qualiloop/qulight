#!/bin/sh
# Install Qulight Observability (the `qulight` binary) on Linux or macOS.
#
#   curl -fsSL https://github.com/qualiloop/qulight/releases/latest/download/install.sh | sh
#   curl -fsSL .../install.sh | sh -s -- --version v0.1.0 --dir /usr/local/bin
#
# What it does: picks the release archive for this OS and CPU, downloads it and the signed
# SHA256SUMS file, checks the signature (with cosign, or else with an authenticated `gh`
# through the release's build provenance attestation) and the archive's SHA-256 against
# SHA256SUMS, then copies `qulight` into the install folder. With neither tool it checks
# the SHA-256 only and says so loudly; --require-signature turns that into a failure.
# It never uses sudo on its own and changes no shell profile.
#
# Options (flags win over environment variables):
#   --version <tag>   QULIGHT_VERSION       release tag, e.g. v0.1.0 [default: latest]
#   --dir <folder>    QULIGHT_INSTALL_DIR   where to put qulight [default: ~/.local/bin]
#   --repo <o/name>   QULIGHT_REPO          GitHub repository [default: qualiloop/qulight]
#                     QULIGHT_DOWNLOAD_URL  base URL holding the release files (mirrors, tests)
#   --require-signature                      fail unless the signature is verified
#   -h, --help

# Everything is inside main, called on the last line, so a download cut short runs nothing.
set -eu

say() { printf 'qulight-install: %s\n' "$*" >&2; }
fail() { say "error: $*"; exit 1; }

usage() {
    cat <<'EOF'
Install Qulight Observability (the qulight binary) on Linux or macOS.

Usage: install.sh [--version <tag>] [--dir <folder>] [--repo <owner/name>] [--require-signature]

  --version <tag>      release tag, e.g. v0.1.0 [default: latest; env QULIGHT_VERSION]
  --dir <folder>       install folder [default: ~/.local/bin; env QULIGHT_INSTALL_DIR]
  --repo <owner/name>  GitHub repository [env QULIGHT_REPO]
  --require-signature  fail unless the signature is verified (needs cosign, or gh logged in)
QULIGHT_DOWNLOAD_URL sets another base URL for the release files (mirrors, tests).
EOF
}

need() { command -v "$1" >/dev/null 2>&1; }

download() { # url dest
    if need curl; then
        curl --proto "$proto" --tlsv1.2 -fsSL --retry 3 -o "$2" "$1"
    elif need wget; then
        if [ "$proto" = '=https' ]; then
            wget -q --https-only -O "$2" "$1"
        else
            wget -q -O "$2" "$1"
        fi
    else
        fail "need curl or wget"
    fi
}

sha256_of() { # file
    if need sha256sum; then
        sha256sum "$1" | cut -d ' ' -f 1
    elif need shasum; then
        shasum -a 256 "$1" | cut -d ' ' -f 1
    elif need openssl; then
        openssl dgst -sha256 -r "$1" | cut -d ' ' -f 1
    else
        fail "need sha256sum, shasum or openssl to check the download"
    fi
}

detect_target() {
    os=$(uname -s)
    arch=$(uname -m)
    case "$arch" in
        x86_64 | amd64) arch=x86_64 ;;
        aarch64 | arm64) arch=aarch64 ;;
        *) fail "no prebuilt binary for CPU '$arch'; build from source (see README.md)" ;;
    esac
    case "$os" in
        Linux) echo "$arch-unknown-linux-musl" ;;
        Darwin)
            # A shell under Rosetta reports x86_64 on Apple silicon; prefer the native build.
            if [ "$arch" = x86_64 ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = 1 ]; then
                arch=aarch64
            fi
            echo "$arch-apple-darwin"
            ;;
        *) fail "no prebuilt binary for '$os'; on Windows use install.ps1" ;;
    esac
}

main() {
    version=${QULIGHT_VERSION:-latest}
    dir=${QULIGHT_INSTALL_DIR:-${HOME:?HOME is not set}/.local/bin}
    repo=${QULIGHT_REPO:-qualiloop/qulight}
    base=${QULIGHT_DOWNLOAD_URL:-}
    require_sig=0

    while [ $# -gt 0 ]; do
        case "$1" in
            --version) [ $# -ge 2 ] || fail "--version needs a value"; version=$2; shift 2 ;;
            --dir) [ $# -ge 2 ] || fail "--dir needs a value"; dir=$2; shift 2 ;;
            --repo) [ $# -ge 2 ] || fail "--repo needs a value"; repo=$2; shift 2 ;;
            --require-signature) require_sig=1; shift ;;
            -h | --help) usage; exit 0 ;;
            *) fail "unknown option '$1' (see --help)" ;;
        esac
    done

    # The repository name goes into URLs and into the signature check's identity pattern.
    case "$repo" in
        */*/* | */ | /* | *[!A-Za-z0-9._/-]*) fail "--repo must look like owner/name, not '$repo'" ;;
        */*) ;;
        *) fail "--repo must look like owner/name, not '$repo'" ;;
    esac
    repo_re=$(printf '%s' "$repo" | sed 's/\./\\./g')

    # Only HTTPS for the official downloads; a mirror set by the user may be plain HTTP.
    proto='=https'
    if [ -n "$base" ]; then
        proto='=https,http'
    else
        if [ "$version" = latest ]; then
            base="https://github.com/$repo/releases/latest/download"
        else
            case "$version" in v*) ;; *) version="v$version" ;; esac
            base="https://github.com/$repo/releases/download/$version"
        fi
    fi

    target=$(detect_target)
    archive="qulight-$target.tar.gz"
    need tar || fail "need tar"

    tmp=$(mktemp -d 2>/dev/null || mktemp -d -t qulight)
    trap 'rm -rf "$tmp"' EXIT
    trap 'exit 130' INT TERM

    download "$base/SHA256SUMS" "$tmp/SHA256SUMS"
    # Only the default latest install can follow a platform fallback. Never
    # substitute a different version for a pin, a mirror, or a failed download.
    if [ "$version" = latest ] && [ "$proto" = '=https' ]; then
        fallback=$(sed -n "s/^[0-9a-f]\{64\}  qulight-$target\.fallback-\(v[0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\)$/\1/p" "$tmp/SHA256SUMS")
        if [ -n "$fallback" ]; then
            case "$fallback" in *[!v0-9.]*) fail "invalid release fallback" ;; esac
            version=$fallback
            say "no new build for $target, installing $version"
            base="https://github.com/$repo/releases/download/$version"
            download "$base/SHA256SUMS" "$tmp/SHA256SUMS"
        fi
    fi
    say "downloading $archive ($version) from $base"
    download "$base/$archive" "$tmp/$archive"

    # The signature is what proves the files come from this repository's release workflow:
    # SHA256SUMS alone comes from the same place as the archive.
    if need cosign; then
        download "$base/SHA256SUMS.sigstore.json" "$tmp/SHA256SUMS.sigstore.json"
        # Only the release workflow of this repository, run for a tag, can have signed it.
        cosign verify-blob             --bundle "$tmp/SHA256SUMS.sigstore.json"             --certificate-oidc-issuer https://token.actions.githubusercontent.com             --certificate-identity-regexp "^https://github\.com/$repo_re/\.github/workflows/release\.yml@refs/tags/v"             "$tmp/SHA256SUMS" >/dev/null 2>&1             || fail "the signature on SHA256SUMS does not verify; not installing"
        say "signature on SHA256SUMS verified (cosign)"
    elif need gh && gh auth status >/dev/null 2>&1; then
        # The build provenance attestation of the archive, made by the release workflow.
        gh attestation verify "$tmp/$archive" --repo "$repo"             --signer-workflow "$repo/.github/workflows/release.yml" >/dev/null 2>&1             || fail "the build provenance attestation of $archive does not verify (gh attestation verify); not installing"
        say "signature on $archive verified (gh attestation verify)"
    elif [ "$require_sig" = 1 ]; then
        fail "--require-signature given but neither cosign nor a logged-in gh is available"
    else
        say "WARNING: ****************************************************************"
        say "WARNING: the signature was NOT checked: neither cosign nor a logged-in gh"
        say "WARNING: (GitHub CLI) is available. Only the SHA-256 is checked, and it comes"
        say "WARNING: from the same place as the archive: it shows the download is whole,"
        say "WARNING: not that it is genuine. Install cosign or run \`gh auth login\` and"
        say "WARNING: run this again, or pass --require-signature to refuse to install."
        say "WARNING: ****************************************************************"
    fi

    expected=$(awk -v f="$archive" '$2 == f || $2 == "*" f { print $1; exit }' "$tmp/SHA256SUMS")
    [ -n "$expected" ] || fail "$archive is not listed in SHA256SUMS"
    actual=$(sha256_of "$tmp/$archive")
    [ "$expected" = "$actual" ] || fail "SHA-256 mismatch for $archive (expected $expected, got $actual)"
    say "SHA-256 matches SHA256SUMS"

    tar -xzf "$tmp/$archive" -C "$tmp"
    [ -f "$tmp/qulight-$target/qulight" ] || fail "archive does not contain qulight-$target/qulight"

    mkdir -p "$dir" || fail "cannot create $dir (try --dir, or run with sudo for a system folder)"
    # Copy then rename, so a running qulight is never left with a half-written file.
    cp "$tmp/qulight-$target/qulight" "$dir/.qulight.new"
    chmod 0755 "$dir/.qulight.new"
    mv -f "$dir/.qulight.new" "$dir/qulight"

    installed=$("$dir/qulight" --version 2>/dev/null || echo "qulight (version unknown)")
    say "installed $installed to $dir/qulight"
    case ":$PATH:" in
        *":$dir:"*) ;;
        *) say "note: $dir is not on your PATH; add it, e.g. export PATH=\"$dir:\$PATH\"" ;;
    esac
    say "start it with: qulight serve"
}

main "$@"
