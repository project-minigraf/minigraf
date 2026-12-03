#!/usr/bin/env python3
"""CLI contract tests for the release-body preflight (no network)."""

import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


CHECKER = Path(__file__).with_name("check_release_body.py")


class ReleaseBodyTests(unittest.TestCase):
    def invoke(self, raw, *, mode="manifest", args=(), expected=0, env_overrides=None):
        """Run a real CLI process and verify that it never edits its input."""
        with tempfile.TemporaryDirectory(prefix="release-body-test-") as tmp:
            root = Path(tmp)
            path = root / ("input.json" if mode == "manifest" else "notes.md")
            path.write_bytes(raw)
            argv = [sys.executable, str(CHECKER)]
            if mode is not None:
                argv.extend(["--" + mode, str(path)])
            argv.extend(str(path) if arg == "{input}" else arg for arg in args)
            env = dict(os.environ, PYTHONDONTWRITEBYTECODE="1", PYTHONUTF8="1",
                       GITHUB_ACTIONS="false")
            for key, value in (env_overrides or {}).items():
                if value is None:
                    env.pop(key, None)
                else:
                    env[key] = value
            result = subprocess.run(
                argv, cwd=root, env=env, capture_output=True, timeout=10,
                check=False,
            )
            stdout = result.stdout.decode("utf-8")
            stderr = result.stderr.decode("utf-8")
            self.assertEqual(result.returncode, expected, (stdout, stderr))
            self.assertEqual(path.read_bytes(), raw, "Preflight modified its input")
            self.assertEqual(
                sorted(p.name for p in root.iterdir()), [path.name],
                "Preflight created an unexpected file",
            )
            if expected == 2:
                self.assertTrue(stderr.strip(), "Invalid input needs a diagnostic")
                return None, stdout, stderr
            report = json.loads(stdout)
            self.assertIsInstance(report, dict)
            self.assertIn(report["status"], ("pass", "warn", "fail"))
            self.assertIsInstance(report["errors"], list)
            self.assertIsInstance(report["warnings"], list)
            self.assertIsInstance(report["measurements"], dict)
            if expected == 1:
                self.assertEqual(report["status"], "fail")
                self.assertTrue(report["errors"])
            else:
                self.assertNotEqual(report["status"], "fail")
                self.assertFalse(report["errors"])
                if report["status"] == "warn":
                    self.assertTrue(report["warnings"])
            return report, stdout, stderr

    @staticmethod
    def manifest(body, **overrides):
        value = {
            "announcement_github_body": body,
            "announcement_tag": "v3.0.0-alpha.1",
            "dist_version": "0.31.0",
        }
        value.update(overrides)
        return json.dumps(value, ensure_ascii=True).encode("utf-8")

    def check_counts(self, report, submitted, *, announcement=None, limit=125_000):
        counts = report["measurements"]
        self.assertEqual(counts["submitted_code_points"], len(submitted))
        self.assertEqual(counts["submitted_utf8_bytes"], len(submitted.encode("utf-8")))
        self.assertEqual(
            counts["submitted_utf16_units"], len(submitted.encode("utf-16-le")) // 2,
        )
        self.assertEqual(
            counts["submitted_sha256"], hashlib.sha256(submitted.encode("utf-8")).hexdigest(),
        )
        self.assertEqual(counts["headroom_code_points"], limit - len(submitted))
        if announcement is not None:
            self.assertEqual(counts["announcement_code_points"], len(announcement))
            self.assertEqual(
                counts["announcement_env_entry_bytes"],
                len(b"ANNOUNCEMENT_BODY=") + len(announcement.encode("utf-8")) + 1,
            )

    def test_ascii_notes_boundaries(self):
        for length, code in ((124_999, 0), (125_000, 0), (125_001, 1)):
            with self.subTest(length=length):
                body = "a" * length
                report, _, _ = self.invoke(body.encode(), mode="notes-file", expected=code)
                self.check_counts(report, body)

    def test_manifest_without_append_preserves_exact_limit(self):
        body = "a" * 125_000
        report, _, _ = self.invoke(self.manifest(body))
        self.check_counts(report, body, announcement=body)

    def test_manifest_appended_lf_boundary(self):
        for length, code in ((124_999, 0), (125_000, 1)):
            with self.subTest(length=length):
                body = "a" * length
                report, _, _ = self.invoke(
                    self.manifest(body), args=["--append-final-lf"], expected=code,
                )
                self.check_counts(report, body + "\n", announcement=body)

    def test_existing_trailing_newlines_are_not_stripped(self):
        body = "release\n\n"
        report, _, _ = self.invoke(self.manifest(body), args=["--append-final-lf"])
        self.check_counts(report, body + "\n", announcement=body)
        report, _, _ = self.invoke(body.encode(), mode="notes-file")
        self.check_counts(report, body)

    def test_notes_crlf_is_not_normalized(self):
        body = "first\r\nsecond\r\n"
        report, _, _ = self.invoke(body.encode(), mode="notes-file")
        self.check_counts(report, body)

    def test_unicode_codepoints_bytes_and_utf16_are_distinct(self):
        body = "é😀e\u0301"
        self.assertEqual((len(body), len(body.encode("utf-8"))), (4, 9))
        report, _, _ = self.invoke(self.manifest(body))
        self.check_counts(report, body, announcement=body)

    def test_json_escapes_are_decoded_before_counting(self):
        value = {"announcement_github_body": "é😀\r\nquoted: \"ok\"\\"}
        reports = []
        for ensure_ascii in (True, False):
            with self.subTest(ensure_ascii=ensure_ascii):
                raw = json.dumps(value, ensure_ascii=ensure_ascii).encode("utf-8")
                report, _, _ = self.invoke(raw)
                self.check_counts(report, value["announcement_github_body"],
                                  announcement=value["announcement_github_body"])
                reports.append(report["measurements"])
        for key in ("submitted_code_points", "submitted_utf8_bytes", "submitted_sha256"):
            self.assertEqual(reports[0][key], reports[1][key])

    def test_default_does_not_impose_a_125000_byte_limit(self):
        for body in ("é" * 62_501, "😀" * 31_251):
            with self.subTest(character=body[0]):
                self.assertGreater(len(body.encode("utf-8")), 125_000)
                report, _, _ = self.invoke(body.encode("utf-8"), mode="notes-file")
                self.check_counts(report, body)

    def test_optional_utf8_budget_boundary(self):
        for suffix, code in (("", 0), ("a", 1)):
            with self.subTest(suffix=suffix):
                body = "é" * 62_500 + suffix
                report, _, _ = self.invoke(
                    body.encode("utf-8"), mode="notes-file",
                    args=["--max-utf8-bytes", "125000"], expected=code,
                )
                self.check_counts(report, body)

    def test_optional_byte_budget_counts_appended_lf(self):
        for length, code in ((9, 0), (10, 1)):
            with self.subTest(length=length):
                body = "a" * length
                report, _, _ = self.invoke(
                    self.manifest(body),
                    args=["--append-final-lf", "--max-utf8-bytes", "10"], expected=code,
                )
                self.check_counts(report, body + "\n", announcement=body)

    def test_env_boundary_includes_name_equals_and_nul(self):
        for suffix, code in (("a", 0), ("aa", 1)):
            with self.subTest(suffix=suffix):
                body = "é" * 65_526 + suffix
                report, _, _ = self.invoke(
                    self.manifest(body), args=["--max-env-bytes", "131072"], expected=code,
                )
                self.check_counts(report, body, announcement=body)

    def test_env_boundary_excludes_lf_added_to_notes_file(self):
        body = "é" * 65_526 + "a"
        report, _, _ = self.invoke(
            self.manifest(body), args=["--max-env-bytes", "131072", "--append-final-lf"],
        )
        self.check_counts(report, body + "\n", announcement=body)

    def test_warning_threshold(self):
        for length, status in ((119_999, "pass"), (120_000, "warn")):
            with self.subTest(length=length):
                report, _, _ = self.invoke(("a" * length).encode(), mode="notes-file")
                self.assertEqual(report["status"], status)

    def test_smaller_project_character_budget(self):
        for length, code in ((10, 0), (11, 1)):
            with self.subTest(length=length):
                body = "a" * length
                report, _, _ = self.invoke(
                    body.encode(), mode="notes-file",
                    args=["--max-chars", "10", "--warn-at", "8"], expected=code,
                )
                self.check_counts(report, body, limit=10)

    def test_max_chars_alone_derives_warning_threshold(self):
        for length, code, status in ((99_999, 0, "pass"), (100_000, 0, "warn"),
                                     (100_001, 1, "fail")):
            with self.subTest(length=length):
                body = "a" * length
                report, _, _ = self.invoke(
                    body.encode(), mode="notes-file", args=["--max-chars", "100000"],
                    expected=code,
                )
                self.assertEqual(report["status"], status)
                self.check_counts(report, body, limit=100_000)

    def assert_annotation(self, stderr, severity):
        annotations = [line for line in stderr.splitlines()
                       if line.startswith(("::warning::", "::error::"))]
        self.assertEqual(len(annotations), 1, stderr)
        self.assertTrue(annotations[0].startswith("::" + severity + "::"), stderr)
        self.assertNotIn("\r", stderr)
        return annotations[0]

    def test_actions_warning_annotation(self):
        report, stdout, stderr = self.invoke(
            b"a" * 120_000, mode="notes-file", env_overrides={"GITHUB_ACTIONS": "true"},
        )
        self.assertEqual(report["status"], "warn")
        self.assert_annotation(stderr, "warning")
        self.assertNotIn("::warning::", stdout)

    def test_actions_size_failure_annotation(self):
        report, stdout, stderr = self.invoke(
            b"a" * 125_001, mode="notes-file", expected=1,
            env_overrides={"GITHUB_ACTIONS": "true"},
        )
        self.assertEqual(report["status"], "fail")
        self.assert_annotation(stderr, "error")
        self.assertNotIn("::error::", stdout)

    def test_actions_input_failure_annotation(self):
        _, stdout, stderr = self.invoke(
            b"{", expected=2, env_overrides={"GITHUB_ACTIONS": "true"},
        )
        self.assert_annotation(stderr, "error")
        self.assertNotIn("::error::", stdout)

    def test_plain_diagnostics_outside_github_actions(self):
        for value in (None, "false", "TRUE"):
            for raw, code, label in ((b"a" * 120_000, 0, "WARNING:"),
                                     (b"a" * 125_001, 1, "ERROR:")):
                with self.subTest(github_actions=value, expected=code):
                    _, _, stderr = self.invoke(
                        raw, mode="notes-file", expected=code,
                        env_overrides={"GITHUB_ACTIONS": value},
                    )
                    self.assertIn(label, stderr)
                    self.assertNotIn("::warning::", stderr)
                    self.assertNotIn("::error::", stderr)

    def test_actions_duplicate_key_cannot_inject_a_workflow_command(self):
        key = json.dumps("duplicate%0A\r\n::warning::INJECTED_KEY")
        raw = ('{"announcement_github_body":"valid",' + key + ':1,' + key + ':2}').encode()
        _, _, stderr = self.invoke(
            raw, expected=2, env_overrides={"GITHUB_ACTIONS": "true"},
        )
        annotation = self.assert_annotation(stderr, "error")
        self.assertIn("%250A", annotation)
        self.assertFalse(any(line.startswith("::warning::") for line in stderr.splitlines()))

    def test_actions_missing_path_cannot_inject_a_workflow_command(self):
        path = "missing%0D\r\n::warning::INJECTED_PATH.json"
        _, _, stderr = self.invoke(
            b"unused", mode=None, args=["--manifest", path], expected=2,
            env_overrides={"GITHUB_ACTIONS": "true"},
        )
        annotation = self.assert_annotation(stderr, "error")
        self.assertIn("%250D", annotation)
        self.assertFalse(any(line.startswith("::warning::") for line in stderr.splitlines()))

    def test_actions_parser_error_escapes_percent_cr_and_lf(self):
        argument = "--unknown%0A\r\n::warning::INJECTED_ARGUMENT"
        _, _, stderr = self.invoke(
            self.manifest("release"), args=[argument], expected=2,
            env_overrides={"GITHUB_ACTIONS": "true"},
        )
        annotation = self.assert_annotation(stderr, "error")
        self.assertIn("--unknown%250A%0D%0A::warning::INJECTED_ARGUMENT", annotation)
        self.assertFalse(any(line.startswith("::warning::") for line in stderr.splitlines()))

    def test_matching_tag_and_dist_version(self):
        report, _, _ = self.invoke(
            self.manifest("release"),
            args=["--expected-tag", "v3.0.0-alpha.1", "--expected-dist-version", "0.31.0"],
        )
        self.check_counts(report, "release", announcement="release")

    def test_mismatching_tag_or_dist_version(self):
        for flag, expected in (("--expected-tag", "v9.0.0"),
                               ("--expected-dist-version", "0.0.1")):
            with self.subTest(flag=flag):
                self.invoke(self.manifest("release"), args=[flag, expected], expected=2)

    def test_missing_or_invalid_expected_metadata(self):
        for key, flag in (("announcement_tag", "--expected-tag"),
                          ("dist_version", "--expected-dist-version")):
            for value in (None, 31, "missing"):
                with self.subTest(key=key, value=value):
                    data = {"announcement_github_body": "release"}
                    if value != "missing":
                        data[key] = value
                    self.invoke(json.dumps(data).encode(), args=[flag, "expected"], expected=2)

    def test_malformed_json(self):
        for raw in (b"{", b"not-json", b'{"announcement_github_body":"ok"} garbage'):
            with self.subTest(raw=raw):
                self.invoke(raw, expected=2)

    def test_require_changelog_accepts_nonempty_notes(self):
        report, _, _ = self.invoke(
            self.manifest("generated body", announcement_changelog="Release changes"),
            args=["--require-changelog"],
        )
        self.assertEqual(report["status"], "pass")

    def test_require_changelog_rejects_missing_or_invalid_notes(self):
        self.invoke(self.manifest("downloads only"), args=["--require-changelog"], expected=2)
        for changelog in (None, "", " \r\n", 1, []):
            with self.subTest(changelog=changelog):
                self.invoke(
                    self.manifest("downloads only", announcement_changelog=changelog),
                    args=["--require-changelog"], expected=2,
                )

    def test_invalid_manifest_shapes_and_body_types(self):
        values = [None, [], "release", {}, {"unrelated": "text"}]
        values.extend({"announcement_github_body": value}
                      for value in (None, 0, False, [], {}))
        for value in values:
            with self.subTest(value=value):
                self.invoke(json.dumps(value).encode(), expected=2)

    def test_empty_or_whitespace_only_body(self):
        for body in ("", " \t\r\n", "\u2003\u00a0"):
            for mode in ("manifest", "notes-file"):
                with self.subTest(body=repr(body), mode=mode):
                    raw = self.manifest(body) if mode == "manifest" else body.encode("utf-8")
                    self.invoke(raw, mode=mode, expected=2)

    def test_invalid_utf8(self):
        for mode, raw in (("manifest", b'{"announcement_github_body":"\xff"}'),
                          ("notes-file", b"release\xff"),
                          ("notes-file", b"\xed\xa0\x80")):
            with self.subTest(mode=mode, raw=raw):
                self.invoke(raw, mode=mode, expected=2)

    def test_escaped_lone_surrogates(self):
        for body in ("\ud800", "\udfff", "prefix\ud800suffix"):
            with self.subTest(body=repr(body)):
                self.invoke(self.manifest(body), expected=2)

    def test_embedded_nul_is_rejected(self):
        self.invoke(self.manifest("a\0b"), expected=2)
        self.invoke(b"a\0b", mode="notes-file", expected=2)

    def test_duplicate_json_keys_are_rejected(self):
        for raw in (
            b'{"announcement_github_body":"first","announcement_github_body":"second"}',
            b'{"announcement_github_body":"ok","dist_version":"1","dist_version":"1"}',
            b'{"announcement_github_body":"ok","other":{"x":1,"x":2}}',
        ):
            with self.subTest(raw=raw):
                self.invoke(raw, expected=2)

    def test_input_selector_and_missing_file_errors(self):
        self.invoke(b"unused", mode=None, expected=2)
        self.invoke(self.manifest("ok"), args=["--notes-file", "{input}"], expected=2)
        self.invoke(b"unused", mode=None, args=["--manifest", "missing.json"], expected=2)

    def test_manifest_only_options_rejected_for_notes_file(self):
        for args in (["--append-final-lf"], ["--expected-tag", "v1"],
                     ["--expected-dist-version", "0.31.0"], ["--max-env-bytes", "131072"],
                     ["--require-changelog"]):
            with self.subTest(args=args):
                self.invoke(b"release", mode="notes-file", args=args, expected=2)

    def test_invalid_numeric_configuration(self):
        cases = [
            ["--max-chars", "0"], ["--max-chars", "-1"],
            ["--max-chars", "125001"], ["--max-chars", "abc"],
            ["--warn-at", "0"], ["--warn-at", "-1"], ["--warn-at", "125001"],
            ["--max-chars", "100", "--warn-at", "101"],
            ["--max-utf8-bytes", "0"], ["--max-utf8-bytes", "-1"],
            ["--max-env-bytes", "0"], ["--max-env-bytes", "-1"],
        ]
        for args in cases:
            with self.subTest(args=args):
                self.invoke(self.manifest("release"), args=args, expected=2)

    def test_report_and_diagnostics_do_not_expose_the_body(self):
        sentinel = "PRIVATE_RELEASE_BODY_CONTENT_DO_NOT_PRINT_5a71f0"
        for mode in ("manifest", "notes-file"):
            for excess, code in ((0, 0), (125_001, 1)):
                with self.subTest(mode=mode, excess=excess):
                    body = sentinel + "a" * excess
                    raw = self.manifest(body) if mode == "manifest" else body.encode()
                    _, stdout, stderr = self.invoke(raw, mode=mode, expected=code)
                    self.assertNotIn(sentinel, stdout)
                    self.assertNotIn(sentinel, stderr)


if __name__ == "__main__":
    unittest.main()
