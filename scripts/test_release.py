"""Run with python -m unittest discover -s scripts in a virtual environment."""
from itertools import product
from pathlib import Path
import tempfile
import unittest

from release import TARGETS, matrix, verify


def files(target):
    suffix = ".zip" if "windows" in target else ".tar.gz"
    return ("qulight-" + target + suffix, "qulight-" + target + ".bin.gz")


class ReleaseTest(unittest.TestCase):
    def test_selection(self):
        assets = ["SHA256SUMS", "SHA256SUMS.sigstore.json"]
        for target, _, _ in TARGETS.values():
            assets.extend(files(target))
        history = [dict(tag_name=tag, draft=False, prerelease=False,
                        assets=[{"name": name} for name in assets])
                   for tag in ["v0.1.9", "v0.1.10", "v0.2.1"]]
        for flags in product((False, True), repeat=len(TARGETS)):
            for cross in (False, True):
                options = dict(zip(TARGETS, flags), cross_mac=cross)
                if not any(flags):
                    with self.assertRaises(ValueError):
                        matrix(options)
                    continue
                builds = matrix(options)
                self.assertEqual(len(builds), sum(flags))
                with tempfile.TemporaryDirectory() as temp:
                    dist = Path(temp)
                    for build in builds:
                        if cross:
                            self.assertNotEqual(build["os"], "macos-latest")
                        for name in files(build["target"]):
                            (dist / name).write_bytes(b"test")
                    verify(builds, dist, "v0.2.0", history)
                    for key, (target, _, _) in TARGETS.items():
                        marker = dist / f"qulight-{target}.fallback-v0.1.10"
                        self.assertEqual(marker.exists(), not options[key])
                    docker = dist / "qulight-docker.fallback-v0.1.10"
                    self.assertEqual(docker.exists(), not (options["linux_x64"] and options["linux_arm64"]))

    def test_missing_binary_or_no_previous_build_fails(self):
        builds = matrix(dict.fromkeys(TARGETS, True) | {"cross_mac": False})
        with tempfile.TemporaryDirectory() as temp:
            with self.assertRaisesRegex(ValueError, "Missing required"):
                verify(builds, Path(temp), "v1.0.0", [])
            with self.assertRaisesRegex(ValueError, "No previous"):
                verify(builds[-1:], Path(temp), "v1.0.0", [])
