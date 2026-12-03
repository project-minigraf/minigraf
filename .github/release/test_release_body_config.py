#!/usr/bin/env python3
"""CLI tests for the shared cargo-dist transport audit (no network)."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


CHECKER = Path(__file__).with_name("check_release_body.py")
# These fixtures describe the reviewed transport, not a second production pin.
AUDITED_VERSION = "0.31.0"
UNAUDITED_VERSION = "0.32.0"
CONFIG = "dist-workspace.toml"
MANIFEST = "manifest.json"


class ReleaseBodyConfigTests(unittest.TestCase):
    def invoke(self, args, files, *, expected=0):
        """Exercise the real CLI and require every supplied file to stay intact."""
        with tempfile.TemporaryDirectory(prefix="release-body-config-test-") as tmp:
            root = Path(tmp)
            for name, content in files.items():
                (root / name).write_bytes(content)
            env = dict(os.environ, PYTHONDONTWRITEBYTECODE="1", PYTHONUTF8="1")
            result = subprocess.run(
                [sys.executable, "-B", str(CHECKER), *args],
                cwd=root, env=env, capture_output=True, timeout=10, check=False,
            )
            stdout = result.stdout.decode("utf-8")
            stderr = result.stderr.decode("utf-8")
            self.assertEqual(result.returncode, expected, (stdout, stderr))
            self.assertEqual(
                sorted(p.name for p in root.iterdir()), sorted(files),
                "Configuration validation created an unexpected file",
            )
            for name, content in files.items():
                self.assertEqual((root / name).read_bytes(), content,
                                 "Configuration validation changed " + name)
            if expected == 2:
                self.assertEqual(stdout, "", "An invalid config must not yield a usable version")
                self.assertTrue(stderr.strip(), "Invalid input needs a diagnostic")
            return stdout, stderr

    @staticmethod
    def config(version=AUDITED_VERSION):
        return (
            '[workspace]\nmembers = ["cargo:."]\n\n'
            '[dist]\n# Version whose notes transport was audited.\n'
            f'cargo-dist-version = "{version}"\nci = "github"\n'
        ).encode("utf-8")

    @staticmethod
    def manifest(version=AUDITED_VERSION, *, omit_version=False):
        doc = {
            "announcement_github_body": "Release body\n",
            "announcement_changelog": "Release changes",
            "announcement_tag": "v3.0.0-alpha",
        }
        if not omit_version:
            doc["dist_version"] = version
        return json.dumps(doc).encode("utf-8")

    def test_config_only_prints_exact_validated_version(self):
        stdout, stderr = self.invoke(
            ["--check-dist-config", CONFIG], {CONFIG: self.config()},
        )
        self.assertEqual(stdout, AUDITED_VERSION + "\n")
        self.assertEqual(stderr, "")

    def test_config_upgrade_is_rejected_before_providing_installer_version(self):
        self.invoke(
            ["--check-dist-config", CONFIG],
            {CONFIG: self.config(UNAUDITED_VERSION)}, expected=2,
        )

    def test_missing_config_file_is_rejected(self):
        self.invoke(["--check-dist-config", CONFIG], {}, expected=2)

    def test_malformed_or_invalid_utf8_config_is_rejected(self):
        for config in (b'[dist\ncargo-dist-version = "0.31.0"\n',
                       b'[dist]\ncargo-dist-version = "\xff"\n'):
            with self.subTest(config=config):
                self.invoke(["--check-dist-config", CONFIG], {CONFIG: config}, expected=2)

    def test_missing_config_version_or_dist_table_is_rejected(self):
        for config in (b"", b"[dist]\nci = 'github'\n",
                       b"[other]\ncargo-dist-version = '0.31.0'\n",
                       b"dist = 'not a table'\n"):
            with self.subTest(config=config):
                self.invoke(["--check-dist-config", CONFIG], {CONFIG: config}, expected=2)

    def test_nonstring_config_versions_are_rejected(self):
        for value in ("31", "31.0", "true", '["0.31.0"]', '{value = "0.31.0"}'):
            with self.subTest(value=value):
                config = f"[dist]\ncargo-dist-version = {value}\n".encode("utf-8")
                self.invoke(["--check-dist-config", CONFIG], {CONFIG: config}, expected=2)

    def test_empty_or_semver_range_config_is_not_an_audited_exact_version(self):
        for version in ("", "^0.31.0", ">=0.31.0", "0.31", "v0.31.0"):
            with self.subTest(version=version):
                self.invoke(
                    ["--check-dist-config", CONFIG],
                    {CONFIG: self.config(version)}, expected=2,
                )

    def test_audited_manifest_uses_shared_version_policy(self):
        stdout, _ = self.invoke(
            ["--manifest", MANIFEST, "--audited-dist-config", CONFIG,
             "--expected-tag", "v3.0.0-alpha", "--require-changelog", "--append-final-lf"],
            {CONFIG: self.config(), MANIFEST: self.manifest()},
        )
        report = json.loads(stdout)
        self.assertEqual(report["status"], "pass")
        self.assertEqual(report["metadata"]["dist_version"], AUDITED_VERSION)
        self.assertEqual(report["measurements"]["submitted_code_points"],
                         len("Release body\n\n"))

    def test_stale_or_unaudited_manifest_version_is_rejected(self):
        for version in ("0.30.0", UNAUDITED_VERSION):
            with self.subTest(version=version):
                self.invoke(
                    ["--manifest", MANIFEST, "--audited-dist-config", CONFIG],
                    {CONFIG: self.config(), MANIFEST: self.manifest(version)}, expected=2,
                )

    def test_synchronized_config_and_manifest_upgrade_still_needs_transport_audit(self):
        self.invoke(
            ["--manifest", MANIFEST, "--audited-dist-config", CONFIG],
            {CONFIG: self.config(UNAUDITED_VERSION),
             MANIFEST: self.manifest(UNAUDITED_VERSION)}, expected=2,
        )

    def test_missing_or_invalid_manifest_version_is_rejected(self):
        manifests = [self.manifest(omit_version=True)]
        manifests.extend(self.manifest(value) for value in (None, "", 31, True, [], {}))
        for manifest in manifests:
            with self.subTest(manifest=manifest):
                self.invoke(
                    ["--manifest", MANIFEST, "--audited-dist-config", CONFIG],
                    {CONFIG: self.config(), MANIFEST: manifest}, expected=2,
                )

    def test_manifest_audit_also_requires_config_to_exist_and_match(self):
        for files in ({MANIFEST: self.manifest()},
                      {CONFIG: self.config(UNAUDITED_VERSION), MANIFEST: self.manifest()}):
            with self.subTest(files=files):
                self.invoke(
                    ["--manifest", MANIFEST, "--audited-dist-config", CONFIG],
                    files, expected=2,
                )

    def test_explicit_version_cannot_override_or_duplicate_audit_policy(self):
        for version in (AUDITED_VERSION, UNAUDITED_VERSION):
            with self.subTest(version=version):
                self.invoke(
                    ["--manifest", MANIFEST, "--audited-dist-config", CONFIG,
                     "--expected-dist-version", version],
                    {CONFIG: self.config(), MANIFEST: self.manifest()}, expected=2,
                )

    def test_audit_config_requires_a_manifest(self):
        self.invoke(
            ["--notes-file", "notes.md", "--audited-dist-config", CONFIG],
            {CONFIG: self.config(), "notes.md": b"Release body\n"}, expected=2,
        )

    def test_config_only_rejects_body_and_manifest_options(self):
        files = {CONFIG: self.config(), MANIFEST: self.manifest(), "notes.md": b"Release body\n"}
        body_options = (
            ["--manifest", MANIFEST], ["--notes-file", "notes.md"],
            ["--audited-dist-config", CONFIG], ["--expected-tag", "v3.0.0-alpha"],
            ["--expected-dist-version", AUDITED_VERSION], ["--require-changelog"],
            ["--append-final-lf"], ["--max-chars", "125000"],
            ["--warn-at", "120000"], ["--max-utf8-bytes", "125000"],
            ["--max-env-bytes", "131072"],
        )
        for options in body_options:
            with self.subTest(options=options):
                self.invoke(["--check-dist-config", CONFIG, *options], files, expected=2)


if __name__ == "__main__":
    unittest.main()
