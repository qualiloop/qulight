"""Package the binaries attested by the GitHub release workflow. Never publish."""
import argparse
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile
import tomllib
from zipfile import ZipInfo, ZIP_DEFLATED

from wheel.wheelfile import WheelFile

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
REPO = "qualiloop/qulight"
URL = "https://github.com/" + REPO
SUMMARY = "Self-hosted OpenTelemetry tracing for LLM applications and AI agents"
# Both Linux executables are static musl builds with no PT_INTERP.
TARGETS = {
    "x86_64-unknown-linux-musl": ("linux-x64", "manylinux_2_17_x86_64.musllinux_1_2_x86_64"),
    "aarch64-unknown-linux-musl": ("linux-arm64", "manylinux_2_17_aarch64.musllinux_1_2_aarch64"),
    "x86_64-apple-darwin": ("darwin-x64", "macosx_10_12_x86_64"),
    "aarch64-apple-darwin": ("darwin-arm64", "macosx_11_0_arm64"),
    "x86_64-pc-windows-msvc": ("win32-x64", "win_amd64"),
}


def git(*args):
    return subprocess.check_output(["git", *args], cwd=ROOT)


def attest(path, tag, commit):
    subprocess.run([
        "gh", "attestation", "verify", str(path), "--repo", REPO,
        "--signer-workflow", f"{REPO}/.github/workflows/release.yml",
        "--source-ref", f"refs/tags/{tag}", "--source-digest", commit,
    ], check=True)


def fallback_versions(assets, tag, commit):
    manifest = assets / "SHA256SUMS"
    lines = manifest.read_text().splitlines()
    if not any(".fallback-" in line for line in lines):
        return {}
    attest(manifest, tag, commit)
    result = {}
    for line in lines:
        match = re.fullmatch(r"[a-f0-9]{64}  qulight-(.+)\.fallback-v(\d+\.\d+\.\d+)", line)
        if not match:
            continue
        target, version = match.groups()
        if target == "docker":
            continue
        if (target not in TARGETS or target in result
                or (assets / f"qulight-{target}.bin.gz").exists()
                or tuple(map(int, version.split("."))) >= tuple(map(int, tag[1:].split(".")))):
            raise ValueError(f"Invalid platform fallback for {target}")
        result[target] = version
    return result


def verified_binary(assets, target, tag, commit):
    path = assets / f"qulight-{target}.bin.gz"
    checksum = hashlib.sha256(path.read_bytes()).hexdigest()
    if f"{checksum}  {path.name}" not in (assets / "SHA256SUMS").read_text().splitlines():
        raise ValueError(f"Checksum mismatch for {path.name}")
    attest(path, tag, commit)
    return gzip.decompress(path.read_bytes())


def npm_pack(out, version, license_text, manifest, readme, exe, data):
    pkg = {
        "version": version, "description": SUMMARY, "license": "Apache-2.0",
        "homepage": "https://qulight.dev/", "repository": "git+" + URL + ".git",
        "bugs": URL + "/issues", "publishConfig": {"access": "public"}, **manifest,
    }
    name = pkg["name"].removeprefix("@").replace("/", "-")
    files = {"package.json": (json.dumps(pkg, indent=2) + "\n").encode(),
             "README.md": readme, "LICENSE": license_text, exe: data}
    with gzip.GzipFile(out / f"{name}-{version}.tgz", "wb", mtime=0) as gz:
        with tarfile.open(fileobj=gz, mode="w") as tar:
            for key, value in files.items():
                entry = tarfile.TarInfo("package/" + key)
                entry.mode = 0o755 if key == exe else 0o644
                entry.size = len(value)
                tar.addfile(entry, io.BytesIO(value))


def build_wheel(out, version, license_text, sdk, platform, exe, data):
    name = f"qulight-{version}"
    info = name + ".dist-info/"
    meta = f"""Metadata-Version: 2.4
Name: qulight
Version: {version}
Summary: {SUMMARY}
License-Expression: Apache-2.0
License-File: LICENSE
Project-URL: Homepage, https://qulight.dev/
Project-URL: Source, {URL}
Project-URL: Issues, {URL}/issues
Requires-Python: >=3.9
Description-Content-Type: text/markdown

"""
    tags = "".join(f"Tag: py3-none-{p}\n" for p in platform.split("."))
    with WheelFile(str(out / f"{name}-py3-none-{platform}.whl"), "w") as wheel:
        # A native wheel script installs directly into bin/ or Scripts/. No
        # Python wrapper remains in memory while the server is running.
        binary = ZipInfo(f"{name}.data/scripts/{exe}")
        binary.create_system = 3
        binary.external_attr = 0o100755 << 16
        wheel.writestr(binary, data, ZIP_DEFLATED)
        wheel.writestr("qulight.py", sdk)
        wheel.writestr(info + "licenses/LICENSE", license_text)
        wheel.writestr(info + "METADATA", meta.encode() + (HERE / "pypi.md").read_bytes())
        wheel.writestr(info + "WHEEL", "Wheel-Version: 1.0\nGenerator: qulight\nRoot-Is-Purelib: false\n" + tags)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tag", help="stable release tag, such as v0.1.0")
    parser.add_argument("--assets", type=Path, help="reuse downloaded release files")
    parser.add_argument("--out", type=Path, help="new destination directory")
    args = parser.parse_args()
    tag = args.tag
    if not re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", tag):
        parser.error("expected vMAJOR.MINOR.PATCH")
    version = tag[1:]
    base = ROOT / "target" / "registry" / tag
    destination = args.out or base / "packages"
    if destination.exists():
        parser.error(f"{destination} already exists. Choose a new --out directory.")
    commit = git("rev-parse", f"refs/tags/{tag}^{{commit}}").decode().strip()
    manifest = tomllib.loads(git("show", commit + ":Cargo.toml").decode())
    if manifest["workspace"]["package"]["version"] != version:
        parser.error("tag and workspace version disagree")
    license_text = git("show", commit + ":LICENSE")
    sdk = git("show", commit + ":sdk/python/qulight.py")
    os.environ["SOURCE_DATE_EPOCH"] = git("show", "-s", "--format=%ct", commit).decode().strip()
    assets = args.assets or base / "assets"
    if args.assets is None:
        assets.mkdir(exist_ok=True, parents=True)
        subprocess.run(["gh", "release", "download", tag, "--repo", REPO, "--dir", assets,
                        "--pattern", "*.bin.gz", "--pattern", "SHA256SUMS", "--skip-existing"], check=True)

    destination.parent.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory(dir=destination.parent) as tmp:
        stage = Path(tmp) / "packages"
        npm, pypi = stage / "npm", stage / "pypi"
        npm.mkdir(parents=True)
        pypi.mkdir()
        dependencies = {}
        fallbacks = fallback_versions(assets, tag, commit)
        for target, (system, platform) in TARGETS.items():
            package = "@qulight/cli-" + system
            if target in fallbacks:
                dependencies[package] = fallbacks[target]
                print(f"Keep {package} at {fallbacks[target]} and omit its wheel")
                continue
            data = verified_binary(assets, target, tag, commit)
            os_name, cpu = system.split("-")
            exe = "qulight.exe" if os_name == "win32" else "qulight"
            dependencies[package] = version
            npm_pack(npm, version, license_text,
                     {"name": package, "os": [os_name], "cpu": [cpu]},
                     f"# Qulight for {system}\n\nInstall `@qulight/cli` to select the right binary automatically.\n".encode(),
                     "bin/" + exe, data)
            build_wheel(pypi, version, license_text, sdk, platform, exe, data)
        npm_pack(npm, version, license_text, {
            "name": "@qulight/cli", "bin": {"qulight": "cli.cjs"},
            "engines": {"node": ">=18"}, "optionalDependencies": dependencies,
        }, (HERE / "npm.md").read_bytes(), "cli.cjs", (HERE / "cli.cjs").read_bytes())
        stage.rename(destination)
    print(f"Built packages for {tag} at {destination}")


if __name__ == "__main__":
    main()
