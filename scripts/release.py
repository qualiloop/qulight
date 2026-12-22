"""Select release runners and require a complete archive or explicit fallback per target."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys

TARGETS = {
    "linux_x64": ("x86_64-unknown-linux-musl", "ubuntu-24.04", True),
    "linux_arm64": ("aarch64-unknown-linux-musl", "ubuntu-24.04-arm", True),
    "macos_x64": ("x86_64-apple-darwin", "macos-15-intel", False),
    "macos_arm64": ("aarch64-apple-darwin", "macos-latest", True),
    "windows_x64": ("x86_64-pc-windows-msvc", "windows-latest", False),
}


def matrix(options):
    builds = []
    for key, (target, runner, pgo) in TARGETS.items():
        if not options[key]:
            continue
        cross = key == "macos_arm64" and options["cross_mac"]
        builds.append(dict(target=target, os="macos-15-intel" if cross else runner,
                           run=not cross, pgo=pgo and not cross))
    if not builds:
        raise ValueError("Select at least one release platform")
    return builds


def stable(tag):
    if re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", tag):
        return tuple(map(int, tag[1:].split(".")))
    return None


def previous(releases, current, required):
    candidates = [r["tag_name"] for r in releases if not r["draft"] and not r["prerelease"]
                  and stable(r["tag_name"]) and stable(r["tag_name"]) < current
                  and required <= {a["name"] for a in r["assets"]}]
    if not candidates:
        raise ValueError(f"No previous stable release with {sorted(required)}")
    return max(candidates, key=stable)


def verify(builds, dist, tag, history):
    built = {b["target"] for b in builds}
    notes = []
    if any(not b["run"] for b in builds):
        notes.append("The Apple Silicon binary was cross-compiled on Intel macOS without PGO.")
    linux = {target for target, _, _ in TARGETS.values() if "linux" in target}
    if not linux <= built:
        source = previous(history, stable(tag.split("-")[0]),
                          {f"qulight-{target}.bin.gz" for target in linux})
        (dist / f"qulight-docker.fallback-{source}").write_text(source + "\n")
        notes.append(f"The multi-architecture Docker image remains on {source}.")
    for target, _, _ in TARGETS.values():
        name = f"qulight-{target}"
        files = {name + ".bin.gz", name + (".zip" if "windows" in target else ".tar.gz")}
        if target in built:
            for file in files:
                if not (dist / file).is_file() or not (dist / file).stat().st_size:
                    raise ValueError(f"Missing required artifact {file}")
        else:
            if any((dist / file).exists() for file in files):
                raise ValueError(f"Unexpected artifacts for skipped {target}")
            source = previous(history, stable(tag.split("-")[0]),
                              files | {"SHA256SUMS", "SHA256SUMS.sigstore.json"})
            # Include this marker in the signed manifest. Never re-label an old binary.
            (dist / f"{name}.fallback-{source}").write_text(source + "\n")
            notes.append(f"No new build for {target}. Use {source}.")
    return "\n\n".join(notes) + "\n"


if __name__ == "__main__":
    selected = matrix(json.loads(os.environ["OPTIONS"]))
    if sys.argv[1] == "plan":
        with open(os.environ["GITHUB_OUTPUT"], "a") as output:
            print("matrix=" + json.dumps({"include": selected}), file=output)
    elif sys.argv[1] == "verify":
        history = []
        if len(selected) != len(TARGETS):
            history = json.loads(subprocess.check_output([
                "gh", "api", "repos/{owner}/{repo}/releases?per_page=100",
            ]))
        notes = verify(selected, Path("dist"), os.environ["GITHUB_REF_NAME"], history)
        Path("release-notes.md").write_text(notes)
    else:
        raise ValueError("Expected plan or verify")
