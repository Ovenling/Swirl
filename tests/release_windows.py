"""Exercise the Windows release contract locally without publishing anything."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "packaging"))
import release


class WindowsRelease(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        self.source = root / "inputs"
        self.output = root / "release"
        # Exercise assembly independently of the local VCS layout. An exported
        # source tree may be inside an unrelated repository or have no Git data.
        revision = patch.object(release, "capture", return_value="a" * 40)
        revision.start()
        self.addCleanup(revision.stop)
        self.settings, self.version, self.commit = release.inputs()
        self.artifact = self.source / "build-windows"
        self.artifact.mkdir(parents=True)
        self.name = f"Swirl-{self.version}-x64-setup.exe"
        self.installer = self.artifact / self.name
        self.installer.write_bytes(b"tested installer")
        self.checksum = release.digest(self.installer)
        self.metadata = {
            "name": self.name, "system": "x86_64-windows", "version": self.version,
            "commit": self.commit, "sha256": self.checksum,
        }
        release.write_json(self.artifact / "build.json", self.metadata)
        (self.artifact / "SHA256SUMS").write_bytes(f"{self.checksum}  {self.name}\r\n".encode())
        env = patch.dict(os.environ, {
            "APP": self.settings["app"], "VERSION": self.version, "COMMIT": self.commit,
            "GITHUB_REPOSITORY": "example/swirl", "GITHUB_RUN_ID": "123",
            "WINDOWS_SHA256": self.checksum,
        })
        env.start()
        self.addCleanup(env.stop)

    def test_reject_incomplete_or_replaced_installer(self):
        for name in (self.name, "SHA256SUMS", "build.json"):
            with self.subTest(missing=name):
                path = self.artifact / name
                data = path.read_bytes()
                path.unlink()
                with self.assertRaisesRegex(SystemExit, "Missing or unexpected files"):
                    release.collect_windows(self.artifact, self.output, self.version, self.commit)
                path.write_bytes(data)
        self.installer.write_bytes(b"replacement")
        with self.assertRaisesRegex(SystemExit, "differs from the verified build"):
            release.collect_windows(self.artifact, self.output, self.version, self.commit)

    def test_reject_wrong_checksum_or_identity(self):
        for field in self.metadata:
            with self.subTest(field=field):
                release.write_json(self.artifact / "build.json", {**self.metadata, field: "other"})
                with self.assertRaisesRegex(SystemExit, "metadata mismatch"):
                    release.collect_windows(self.artifact, self.output, self.version, self.commit)
        release.write_json(self.artifact / "build.json", self.metadata)
        (self.artifact / "SHA256SUMS").write_text("wrong\n")
        with self.assertRaisesRegex(SystemExit, "checksum mismatch"):
            release.collect_windows(self.artifact, self.output, self.version, self.commit)

    def check_draft(self, assets):
        # Resume a draft whose only missing file is the Windows installer.
        tag = f"v{self.version}"
        draft = {"id": 42, "draft": True, "prerelease": False}
        os.environ.update(GITHUB_EVENT_NAME="push", GITHUB_REF_NAME=tag, GITHUB_REF=f"refs/tags/{tag}")
        for uploaded in (False, True):
            remote = [{"state": "uploaded", "name": name, "digest": digest}
                      for name, digest in assets.items() if name != self.name]

            def api(path, *args):
                if "/assets?" in path:
                    return [remote]
                self.assertTrue(uploaded, "An incomplete draft must not be published")
                self.assertIn("draft=false", args)
                return {**draft, "draft": False, "tag_name": tag, "immutable": True}

            def gh(command, check, **kwargs):
                self.assertTrue(check)
                if command[2] == "verify":
                    self.assertTrue(uploaded)
                    return subprocess.CompletedProcess(command, 0, stderr="")
                self.assertEqual(command, [
                    "gh", "release", "upload", tag, "--repo", os.environ["GITHUB_REPOSITORY"],
                    str(self.output / self.name),
                ])
                if uploaded:
                    remote.append({"state": "uploaded", "name": self.name, "digest": assets[self.name]})

            with (
                self.subTest(uploaded=uploaded),
                patch.object(release, "check_source", return_value=(self.settings, self.version, self.commit)),
                patch.object(release, "verify_tag"),
                patch.object(release, "find_release", return_value=draft),
                patch.object(release, "api", side_effect=api),
                patch.object(release.subprocess, "run", side_effect=gh),
            ):
                if uploaded:
                    release.publish(self.output)
                else:
                    with self.assertRaisesRegex(SystemExit, "Draft is missing"):
                        release.publish(self.output)

    def test_same_release_as_linux(self):
        nix = self.source / "build-nix"
        nix.mkdir()
        release.write_json(nix / "nix-build.json", [
            {"outputs": {"out": f"/nix/store/{'0' * 32}-{package}-{self.version}"}}
            for package in release.NIX_PACKAGES
        ])
        for target in self.settings["native"]:
            directory = self.source / f"build-native-{target}"
            directory.mkdir()
            package = directory / release.package_asset(target, self.version)
            package.write_bytes(target.encode())
            release.write_json(directory / "build.json", {
                "commit": self.commit, "version": self.version, "target": target,
                "image": "fixture@sha256:" + "0" * 64, "imageId": "sha256:" + "1" * 64,
                "sha256": {package.name: release.digest(package)},
            })
        sbom = self.source.parent / "source.spdx.json"
        release.write_json(sbom, {"spdxVersion": "SPDX-2.3"})
        def archive(command, stdout, check):
            self.assertTrue(check)
            self.assertEqual(command[:3], ["git", "archive", "--format=tar.gz"])
            self.assertEqual(command[-1], self.commit)
            stdout.write(b"source archive")

        with patch.object(release.subprocess, "run", side_effect=archive):
            release.assemble(self.source, self.output, sbom)
        manifest = json.loads((self.output / "release-manifest.json").read_text())
        self.assertEqual(manifest["windows"], self.metadata)
        os.environ["RELEASE_SHA256"] = release.digest(self.output / "SHA256SUMS")

        def expected():
            return release.release_assets(self.output, self.settings, self.version, self.commit)

        assets = expected()
        self.assertEqual(assets[self.name], f"sha256:{self.checksum}")
        self.check_draft(assets)
        (self.output / self.name).write_bytes(b"changed")
        with self.assertRaisesRegex(SystemExit, "do not match SHA256SUMS"):
            expected()
        (self.output / self.name).unlink()
        with self.assertRaisesRegex(SystemExit, "Missing or unexpected files"):
            expected()


if __name__ == "__main__":
    unittest.main()
