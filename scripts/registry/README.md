# Package a Qulight release

These tools build local artifacts. The GitHub release and the installed server
are independent of the registries.

- npm uses `@qulight/cli` and five optional native packages in the `@qulight`
  scope. npm selects the host platform. There are no install scripts.
- PyPI uses the global project name `qulight`. One platform wheel installs the
  native executable and the tagged `sdk/python/qulight.py`. The CLI version
  determines the package version. The tracing module reports its own version.
- Both use the existing Windows x64, Linux x64 and arm64, and macOS Intel and
  Apple silicon binaries. Linux uses static binaries on both glibc and musl.
  Check the deployment targets in `TARGETS` again if the toolchain changes.

## Build

From the repository root, use Python 3.11 or newer in a fresh virtual environment,
Node with npm, and a signed-in GitHub CLI with `gh attestation verify`.
Fetch the release tag first if your checkout lacks it.

```sh
python -m pip install wheel==0.48.0 twine==7.0.0
python scripts/registry/build.py v0.1.0
out=target/registry/v0.1.0/packages
python -m twine check --strict "$out"/pypi/*.whl
for file in "$out"/npm/*.tgz; do
  npm publish --dry-run --offline --ignore-scripts --access public "$file" || exit 1
done
```

The build checks the workspace version, release checksums and GitHub attestations
for the release workflow, tag and commit. It reads the Python module and license
from that commit. Use `--assets DIR` to reuse downloaded files and `--out DIR` for
a fresh output directory. Keep the tarballs and wheels outside source control.

## Test the packaged application

In a fresh disposable directory, set `repo` to the absolute checkout path and
activate a new virtual environment. This example is for Linux x64. Substitute
the matching npm platform tarball on other systems.

```sh
out="$repo/target/registry/v0.1.0/packages"
python -m pip install --no-index --find-links "$out/pypi" qulight==0.1.0
npm init -y
npm install --offline --ignore-scripts --no-audit --no-fund \
  "$out/npm/qulight-cli-0.1.0.tgz" "$out/npm/qulight-cli-linux-x64-0.1.0.tgz"
npx --offline qulight --version
python -I "$repo/scripts/registry/smoke.py" node_modules/@qulight/cli/cli.cjs
```

The check starts a server on a free loopback port, sends a synthetic Python
trace, reads its ID with the npm CLI, checks error propagation and stops the
server. It uses a temporary store and no model calls.

## Publication order

Confirm control of the npm organization and the PyPI project before publishing.
An organization on PyPI manages access without reserving the project name.

For partial releases, the launcher pins skipped platforms to their previous
native packages. Verify these versions are available before publishing.
PyPI receives only newly built wheels. An unpinned pip install selects the
latest compatible wheel. Test on a selected platform if Linux x64 was skipped.

1. Publish the new native npm tarballs with public access. Verify all five
   exact versions are accessible anonymously before publishing the launcher.
2. Publish the matching `qulight-cli-0.1.0.tgz` launcher with public access.
   Check `npx @qulight/cli@0.1.0 --version` in an empty directory.
3. Run the **Publish to PyPI** workflow on main with the existing release tag.
   It verifies the binaries, tests a local installation when Linux x64 is included
   and uploads the wheels through the PyPI trusted publisher for `pypi.yml` and the
   `pypi` environment. Check
   `uvx qulight@0.1.0 --version` and test `import qulight` with a fresh pip install.
4. Update the public install guide after the live registry checks pass.

For an upgrade, use the package manager that installed Qulight. Leave automatic
binary replacement off. A login service needs an installation path that remains
available after the current shell exits.
