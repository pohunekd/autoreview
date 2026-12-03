#!/usr/bin/env python3

from __future__ import annotations

import base64
import contextlib
import importlib.util
import io
import json
import os
import pty
import select
import shutil
import subprocess
import sys
import tempfile
import termios
import time
import tomllib
import unittest
from importlib.machinery import SourceFileLoader
from unittest import mock
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
COMMITTER = ["-c", "user.name=Test", "-c", "user.email=test@example.invalid"]
UNSIGNED = ["-c", "commit.gpgsign=false"]
# The adapter starts as `env -S python3 -I`. The tests' interpreter comes first, so macOS does
# not run it with Apple's older /usr/bin/python3.
CHILD_PATH = f"{Path(sys.executable).parent}:/usr/bin:/bin"
# The output envelope that the adapter reports, and the stream-json output of the fake agy
# that holds it as its result event.
AGY_STDOUT = '{"status":"SUCCESS"}'
AGY_STREAM = '{"event":"init","init":{}}\n{"event":"result","result":{"status":"SUCCESS"}}\n'
PROFILE_ARGUMENTS = ["--model", "Gemini 3 Pro", "--effort", "high"]


def load_module(name: str, path: Path):
    specification = importlib.util.spec_from_loader(name, SourceFileLoader(name, str(path)))
    if specification is None or specification.loader is None:
        raise RuntimeError(f"Unable to load {path}")
    module = importlib.util.module_from_spec(specification)
    specification.loader.exec_module(module)
    return module


wrapper = load_module("agy_adapter", ROOT / "agy-adapter")
installer = load_module("render_profile", ROOT / "render_profile.py")


def structured_request(prompt: str = "Review the pull request.") -> dict:
    return {
        "protocol": "autoreview-agy/v1",
        "prompt": prompt,
        "json_schema": {"type": "object", "properties": {"b": {}, "a": {}}},
    }


class InputFrameTests(unittest.TestCase):
    def test_reads_a_framed_utf8_prompt(self) -> None:
        prompt = "Příliš žluťoučký\rkůň"
        frame = (
            wrapper.BRACKETED_PASTE_START
            + prompt.encode("utf-8")
            + wrapper.BRACKETED_PASTE_END
            + wrapper.SUBMIT
        )

        self.assertEqual(wrapper.read_framed_prompt(io.BytesIO(frame), 4096), prompt)

    def test_rejects_a_frame_without_markers_and_an_oversized_prompt(self) -> None:
        with self.assertRaisesRegex(wrapper.InputFrameError, "start marker"):
            wrapper.read_framed_prompt(io.BytesIO(b"plain prompt\r"), 4096)
        frame = (
            wrapper.BRACKETED_PASTE_START
            + b"too-large"
            + wrapper.BRACKETED_PASTE_END
            + wrapper.SUBMIT
        )
        with self.assertRaisesRegex(wrapper.InputFrameError, "byte limit"):
            wrapper.read_framed_prompt(io.BytesIO(frame), 3)


class RequestTests(unittest.TestCase):
    def test_parses_a_structured_request_and_canonicalizes_its_schema(self) -> None:
        prompt, schema = wrapper.parse_request(json.dumps(structured_request()), 4096)

        self.assertEqual(prompt, "Review the pull request.")
        self.assertEqual(schema, '{"properties":{"a":{},"b":{}},"type":"object"}')

    def test_refuses_every_request_that_is_not_the_agy_envelope(self) -> None:
        schema = {"type": "object"}
        for raw in (
            "Review this code.",
            '{"protocol":"another-system/v1"}',
            json.dumps({"protocol": "autoreview-claude/v1", "prompt": "x", "json_schema": schema}),
            json.dumps({"protocol": "autoreview-agy/v2", "prompt": "x", "json_schema": schema}),
            json.dumps({"protocol": "autoreview-agy/v1", "prompt": "missing schema"}),
            json.dumps({"protocol": "autoreview-agy/v1", "prompt": "", "json_schema": schema}),
            json.dumps({"protocol": "autoreview-agy/v1", "prompt": "x", "json_schema": {}}),
            json.dumps(
                {"protocol": "autoreview-agy/v1", "prompt": "x", "json_schema": schema, "more": 1}
            ),
        ):
            with self.subTest(raw=raw):
                with self.assertRaises(wrapper.InputFrameError):
                    wrapper.parse_request(raw, 4096)

    def test_refuses_a_schema_over_the_byte_limit(self) -> None:
        with self.assertRaisesRegex(wrapper.InputFrameError, "byte limit"):
            wrapper.parse_request(json.dumps(structured_request()), 10)

    def test_profile_arguments_are_one_model_and_one_effort(self) -> None:
        self.assertEqual(
            wrapper.parse_profile_arguments(["--effort", "low", "--model", "gemini-3-pro"]),
            ["--model", "gemini-3-pro", "--effort", "low"],
        )
        self.assertEqual(
            wrapper.parse_profile_arguments(PROFILE_ARGUMENTS), PROFILE_ARGUMENTS
        )

    def test_profile_arguments_refuse_everything_else(self) -> None:
        model = ["--model", "m"]
        effort = ["--effort", "high"]
        for arguments in (
            [],
            model,
            effort,
            [*model, *effort, *model],
            [*model, *effort, "--mode", "auto"],
            [*model, *effort, "--dangerously-skip-permissions"],
            [*model, *effort, "--add-dir", "/"],
            [*model, *effort, "--settings", "{}"],
            [*model, *effort, "--json-schema", "{}"],
            [*model, *effort, "--remote-agent"],
            [*model, *effort, "-c"],
            [*model, *effort, "--resume", "x"],
            [*model, *effort, "-p"],
            [*model, "--effort"],
            ["--model=m", *effort],
            ["--model", "-bad", *effort],
            ["--model", "has;semicolon", *effort],
            ["--model", "x" * 101, *effort],
            [*model, "--effort", "ultra"],
        ):
            with self.subTest(arguments=arguments):
                with self.assertRaises(wrapper.InputFrameError):
                    wrapper.parse_profile_arguments(arguments)

    def test_no_tool_call_is_allowed_without_approval(self) -> None:
        permissions = wrapper.SESSION_SETTINGS["permissions"]
        self.assertEqual(permissions["allow"], [])
        for action in (
            "command",
            "download_url",
            "execute_url",
            "mcp",
            "read_file",
            "read_url",
            "write_file",
        ):
            self.assertIn(f"{action}(*)", permissions["deny"])

    def test_agy_arguments_end_with_the_fixed_read_only_tail(self) -> None:
        arguments = wrapper.agy_arguments("/usr/bin/agy", PROFILE_ARGUMENTS, '{"type":"object"}')

        self.assertEqual(arguments[:5], ["/usr/bin/agy", *PROFILE_ARGUMENTS])
        self.assertEqual(arguments[5:7], ["--sandbox", "--settings"])
        settings = json.loads(arguments[7])
        self.assertIn("write_file(*)", settings["permissions"]["deny"])
        self.assertEqual(
            arguments[8:],
            [
                "--disable-slash-commands",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--json-schema",
                '{"type":"object"}',
            ],
        )

    def test_the_result_event_of_the_stream_is_the_reported_envelope(self) -> None:
        result = '{"event":"result","result":{"status":"SUCCESS","response":"café"}}'
        stream = f'{{"event":"init"}}\nnot json\n{result}\n'.encode()
        self.assertEqual(
            wrapper.final_envelope(stream), '{"status":"SUCCESS","response":"café"}'.encode()
        )
        for unusable in (b"", b'{"event":"init"}\n', f"{result}\n{result}\n".encode()):
            with self.subTest(stream=unusable):
                self.assertEqual(wrapper.final_envelope(unusable), unusable)

    def test_the_prompt_is_one_stream_json_user_event(self) -> None:
        line = wrapper.stream_input('say "hi"\né')
        self.assertTrue(line.endswith(b"\n"))
        self.assertEqual(line.count(b"\n"), 1)
        self.assertEqual(
            json.loads(line),
            {"event": "user", "message": {"content": 'say "hi"\né'}},
        )

    def test_agy_run_drops_session_identity_and_github_tokens(self) -> None:
        environment = {
            "PATH": "/usr/bin",
            "HOME": "/tmp/home",
            "POHUNEK_SESSION_ID": "s",
            "POHUNEK_DAEMON_ID": "d",
            "GH_TOKEN": "t",
            "GITHUB_TOKEN": "t",
            "GH_ENTERPRISE_TOKEN": "t",
            "GITHUB_ENTERPRISE_TOKEN": "t",
            "MATRIX_ACCESS_TOKEN": "t",
            "AUTOREVIEW_GH_TOKEN": "t",
            "AGY_CLI_DISABLE_AUTO_UPDATE": "1",
        }

        self.assertEqual(
            wrapper.agy_environment(environment),
            {"PATH": "/usr/bin", "HOME": "/tmp/home", "AGY_CLI_DISABLE_AUTO_UPDATE": "1"},
        )

    def test_result_envelope_preserves_process_streams_exactly(self) -> None:
        framed = wrapper.result_envelope(7, b'{"a":1}\n', b"notice\x1b[0m", "base")
        envelope = json.loads(framed)

        self.assertTrue(framed.endswith(b"\n"))
        self.assertEqual(
            envelope,
            {
                "protocol": "autoreview-agy/v1",
                "mode": "structured",
                "exit_code": 7,
                "stdout_base64": base64.b64encode(b'{"a":1}\n').decode("ascii"),
                "stderr_base64": base64.b64encode(b"notice\x1b[0m").decode("ascii"),
                "checked_checkout": "base",
            },
        )


class ProjectConfigTests(unittest.TestCase):
    def scan(self, *paths: str, links: dict[str, str] | None = None) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for path in paths:
                target = root / path
                if path.endswith("/"):
                    target.mkdir(parents=True, exist_ok=True)
                else:
                    target.parent.mkdir(parents=True, exist_ok=True)
                    target.write_text("{}", encoding="utf-8")
            for path, destination in (links or {}).items():
                (root / path).parent.mkdir(parents=True, exist_ok=True)
                (root / path).symlink_to(destination)
            wrapper.verify_no_project_config(str(root))

    def test_refuses_every_listed_entry_at_the_root_and_deeper(self) -> None:
        entries = [
            ".agents/hooks.json",
            ".agents/mcp_config.json",
            ".agents/plugins/",
            ".agents/plugins.json",
            ".agents/skills.json",
            ".agents/agents/",
            ".gemini/settings.json",
            ".gemini/hooks.json",
            ".gemini/mcp_config.json",
        ]
        for entry in entries:
            for prefix in ("", "packages/service/"):
                with self.subTest(entry=entry, prefix=prefix):
                    with self.assertRaises(wrapper.ProjectConfigError):
                        self.scan(prefix + entry)

    def test_refuses_a_link_named_like_an_entry(self) -> None:
        with self.assertRaises(wrapper.ProjectConfigError):
            self.scan(links={".agents/hooks.json": "/nonexistent"})

    def test_refuses_a_linked_folder_named_like_an_entry_folder(self) -> None:
        # The walk does not enter a linked folder, so the link itself is refused.
        for name in (".agents", ".gemini"):
            for prefix in ("", "packages/service/"):
                with self.subTest(name=name, prefix=prefix):
                    with self.assertRaises(wrapper.ProjectConfigError):
                        self.scan("tools/cfg/hooks.json", links={prefix + name: "tools/cfg"})

    def test_refuses_names_that_differ_only_in_case(self) -> None:
        for entry in (".Agents/Hooks.json", ".GEMINI/Settings.json", ".agents/PLUGINS/"):
            with self.subTest(entry=entry):
                with self.assertRaises(wrapper.ProjectConfigError):
                    self.scan(entry)

    def test_accepts_rule_files_skill_folders_and_unrelated_names(self) -> None:
        self.scan(
            "AGENTS.md",
            "GEMINI.md",
            ".agents/rules/style.md",
            ".agents/skills/review/SKILL.md",
            "hooks.json",
            "src/.agents-notes/hooks.json",
            ".git/.agents/hooks.json",
        )


class CheckoutTests(unittest.TestCase):
    """A base checkout starts at the base branch tip; agy reads the head through git."""

    def setUp(self) -> None:
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        (self.root / "home").mkdir()
        self.environment = {
            "PATH": CHILD_PATH,
            "HOME": str(self.root / "home"),
            "GIT_CONFIG_GLOBAL": "/dev/null",
            "GIT_CONFIG_NOSYSTEM": "1",
        }
        source = self.root / "source"
        self.git(self.root, "init", "--quiet", "--initial-branch=main", str(source))
        self.base_sha = self.commit(source, "base")
        self.git(source, "checkout", "--quiet", "-b", "feature")
        (source / "change.txt").write_text("changed line\n", encoding="utf-8")
        self.git(source, "add", "change.txt")
        self.head_sha = self.commit(source, "pull request")
        self.git(source, "checkout", "--quiet", "main")
        self.tip_sha = self.commit(source, "base moves on")
        origin = self.root / "origin.git"
        self.git(self.root, "init", "--quiet", "--bare", str(origin))
        self.git(source, "push", "--quiet", str(origin), "main", "feature:refs/pull/9/head")
        self.checkout = self.root / "checkout"
        self.git(self.root, "init", "--quiet", str(self.checkout))
        self.git(self.checkout, "remote", "add", "origin", origin.as_uri())
        self.git(self.checkout, "fetch", "--quiet", "origin", "main", "refs/pull/9/head")
        self.git(self.checkout, "checkout", "--quiet", "--detach", self.tip_sha)

    def git(self, cwd: Path, *arguments: str) -> str:
        return subprocess.run(
            ["git", *arguments],
            cwd=cwd,
            env=self.environment,
            check=True,
            capture_output=True,
            text=True,
        ).stdout.strip()

    def commit(self, cwd: Path, message: str) -> str:
        self.git(cwd, *COMMITTER, *UNSIGNED, "commit", "--quiet", "--allow-empty", "-m", message)
        return self.git(cwd, "rev-parse", "HEAD")

    def prompt(self, checkout: str | None = "base") -> str:
        lines = (
            "Review the pull request.\n\nTrusted request context:\n"
            f"- Trusted head SHA: {self.head_sha}\n- Trusted base SHA: {self.base_sha}\n"
            f"- Trusted diff base SHA: {self.base_sha}\n"
        )
        if checkout is not None:
            lines += f"- Trusted checkout: {checkout}\n"
        return lines

    def install(self, during_run: str = "", version: str = "1.5.17") -> tuple[Path, Path]:
        """Installs the adapter with a fake agy that runs `during_run` and answers."""
        fake = self.root / "fake-agy"
        fake.write_text(
            "#!/bin/sh\n"
            'if [ "$#" -eq 1 ] && [ "$1" = --version ]; then\n'
            f"  echo '{version}'\n"
            "  exit 0\n"
            "fi\n"
            f"printf '%s\\n' \"$@\" >{self.root / 'agy-arguments'}\n"
            f"cat >{self.root / 'agy-stdin'}\n"
            f"{during_run}\n"
            f"printf '%s' '{AGY_STREAM}'\n",
            encoding="utf-8",
        )
        fake.chmod(0o755)
        (self.root / "bin").mkdir(exist_ok=True)
        script = self.root / "bin" / "agy-adapter"
        shutil.copy(ROOT / "agy-adapter", script)
        script.chmod(0o755)
        sidecar = Path(str(script) + wrapper.SIDECAR_SUFFIX)
        sidecar.write_text(f"{fake}\n", encoding="utf-8")
        sidecar.chmod(0o600)
        return script, fake

    def run_adapter(
        self,
        prompt: str,
        during_run: str = "",
        request: dict | None = None,
        version: str = "1.5.17",
    ) -> tuple[dict | None, str, int | None]:
        """Runs the adapter; returns its result line, its stderr and an early exit status."""
        script, fake = self.install(during_run, version)
        request = request or structured_request(prompt)
        primary, secondary = pty.openpty()
        process = subprocess.Popen(
            [str(script), str(fake), "262144", *PROFILE_ARGUMENTS],
            env=self.environment,
            cwd=self.checkout,
            stdin=secondary,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        os.close(secondary)
        line = b""
        status = None
        try:
            deadline = time.monotonic() + 10
            while termios.tcgetattr(primary)[3] & termios.ICANON:
                if process.poll() is not None:
                    break
                self.assertLess(time.monotonic(), deadline, "the adapter never read its input")
                time.sleep(0.01)
            if process.poll() is None:
                frame = wrapper.BRACKETED_PASTE_START + json.dumps(request).encode("utf-8")
                os.write(primary, frame + wrapper.BRACKETED_PASTE_END + wrapper.SUBMIT)
            # The adapter keeps running after its one result line, so read only that line.
            deadline = time.monotonic() + 30
            while not line.endswith(b"\n"):
                remaining = deadline - time.monotonic()
                self.assertGreater(remaining, 0, f"no result line, read {line!r}")
                ready, _, _ = select.select([process.stdout], [], [], remaining)
                if ready:
                    chunk = os.read(process.stdout.fileno(), 65536)
                    if not chunk:
                        status = process.wait(timeout=10)
                        break
                    line += chunk
        finally:
            process.kill()
            _, stderr = process.communicate()
            os.close(primary)
        return (json.loads(line) if line else None), stderr.decode("utf-8"), status

    def agy_ran(self) -> bool:
        return (self.root / "agy-arguments").exists()

    def assert_refused(self, result: dict | None, refusal: str, message: str) -> None:
        self.assertIsNotNone(result)
        self.assertEqual(
            set(result),
            {"protocol", "mode", "exit_code", "stdout_base64", "stderr_base64", "refusal"},
        )
        self.assertEqual(result["refusal"], refusal)
        self.assertEqual(result["exit_code"], wrapper.EXIT_USAGE)
        self.assertEqual(result["stdout_base64"], "")
        self.assertIn(message, base64.b64decode(result["stderr_base64"]).decode("utf-8"))

    def test_base_checkout_runs_agy_and_leaves_the_checkout_unchanged(self) -> None:
        refs = self.git(self.checkout, "for-each-ref")

        result, stderr, _ = self.run_adapter(self.prompt())

        self.assertEqual(result["protocol"], "autoreview-agy/v1")
        self.assertEqual(result["mode"], "structured")
        self.assertEqual(result["exit_code"], 0, result)
        self.assertNotIn("refusal", result)
        self.assertEqual(result["checked_checkout"], "base")
        self.assertEqual(base64.b64decode(result["stdout_base64"]).decode(), AGY_STDOUT)
        self.assertEqual(stderr, "")
        self.assertEqual(self.git(self.checkout, "rev-parse", "HEAD"), self.tip_sha)
        self.assertEqual(self.git(self.checkout, "status", "--porcelain"), "")
        self.assertEqual(self.git(self.checkout, "for-each-ref"), refs)
        # The prompt goes on stdin and the schema is canonical in the arguments.
        diff = self.git(self.checkout, "diff", f"{self.base_sha}...{self.head_sha}") + "\n"
        self.assertIn("+changed line", diff)
        self.assertEqual(
            (self.root / "agy-stdin").read_bytes(),
            wrapper.stream_input(wrapper.prompt_with_diff(self.prompt(), diff)),
        )
        arguments = (self.root / "agy-arguments").read_text(encoding="utf-8").splitlines()
        self.assertEqual(arguments[:4], PROFILE_ARGUMENTS)
        self.assertEqual(arguments[4], "--sandbox")
        self.assertEqual(arguments[-1], '{"properties":{"a":{},"b":{}},"type":"object"}')

    def test_head_missing_from_the_checkout_is_refused_before_agy_runs(self) -> None:
        self.git(self.checkout, "update-ref", "-d", "refs/remotes/origin/main")
        shutil.rmtree(self.checkout / ".git")
        self.git(self.root, "init", "--quiet", str(self.checkout))
        self.git(self.checkout, "remote", "add", "origin", (self.root / "origin.git").as_uri())
        self.git(self.checkout, "fetch", "--quiet", "origin", "main")
        self.git(self.checkout, "checkout", "--quiet", "--detach", self.tip_sha)

        result, stderr, _ = self.run_adapter(self.prompt())

        self.assert_refused(result, "head_unavailable", "head is unavailable")
        self.assertEqual(stderr, "")
        self.assertFalse(self.agy_ran())

    def test_a_diff_over_the_limit_is_refused_not_cut(self) -> None:
        with mock.patch.object(wrapper, "DIFF_MAXIMUM_BYTES", 10):
            with self.assertRaises(wrapper.DiffTooLargeError):
                wrapper.read_change_diff(self.prompt(), str(self.checkout))
        self.assertIn("+changed line", wrapper.read_change_diff(self.prompt(), str(self.checkout)))

    def test_a_request_without_a_diff_base_is_refused_before_agy_runs(self) -> None:
        prompt = self.prompt().replace(f"- Trusted diff base SHA: {self.base_sha}\n", "")
        result, _, _ = self.run_adapter(prompt)
        self.assert_refused(result, "checkout_invalid", "diff base")
        self.assertFalse(self.agy_ran())

    def with_diff_base(self, sha: str) -> str:
        return self.prompt().replace(
            f"- Trusted diff base SHA: {self.base_sha}", f"- Trusted diff base SHA: {sha}"
        )

    def test_a_previous_head_missing_from_the_checkout_falls_back_to_the_full_diff(self) -> None:
        diff = wrapper.read_change_diff(self.with_diff_base("1" * 40), str(self.checkout))
        self.assertTrue(diff.startswith(wrapper.FULL_DIFF_NOTE))
        self.assertIn("+changed line", diff)

    def test_an_incremental_diff_is_the_range_from_the_previous_head(self) -> None:
        self.git(self.checkout, "fetch", "--quiet", "origin", "refs/pull/9/head")
        later = self.root / "later"
        self.git(self.root, "clone", "--quiet", str(self.root / "origin.git"), str(later))
        self.git(later, "checkout", "--quiet", "--detach", self.head_sha)
        (later / "second.txt").write_text("second line\n", encoding="utf-8")
        self.git(later, "add", "second.txt")
        new_head = self.commit(later, "second change")
        self.git(later, "push", "--quiet", "origin", f"{new_head}:refs/pull/9/head")
        self.git(self.checkout, "fetch", "--quiet", "origin", "refs/pull/9/head")
        prompt = self.with_diff_base(self.head_sha).replace(
            f"- Trusted head SHA: {self.head_sha}", f"- Trusted head SHA: {new_head}"
        )

        diff = wrapper.read_change_diff(prompt, str(self.checkout))

        self.assertIn("+second line", diff)
        self.assertNotIn("+changed line", diff)

    def test_an_incremental_range_after_rewritten_history_shows_the_whole_change(self) -> None:
        later = self.root / "later"
        self.git(self.root, "clone", "--quiet", str(self.root / "origin.git"), str(later))
        self.git(later, "checkout", "--quiet", "--detach", self.base_sha)
        (later / "change.txt").write_text("rewritten line\n", encoding="utf-8")
        self.git(later, "add", "change.txt")
        rewritten = self.commit(later, "rewritten pull request")
        self.git(later, "push", "--quiet", "origin", f"+{rewritten}:refs/pull/9/head")
        self.git(self.checkout, "fetch", "--quiet", "origin", "+refs/pull/9/head:refs/pr")
        prompt = self.with_diff_base(self.head_sha).replace(
            f"- Trusted head SHA: {self.head_sha}", f"- Trusted head SHA: {rewritten}"
        )

        diff = wrapper.read_change_diff(prompt, str(self.checkout))

        self.assertTrue(diff.startswith(wrapper.FULL_DIFF_NOTE))
        self.assertIn("+rewritten line", diff)

    def test_an_incremental_range_with_a_merged_in_base_update_shows_the_whole_change(self) -> None:
        later = self.root / "later"
        self.git(self.root, "clone", "--quiet", str(self.root / "origin.git"), str(later))
        self.git(later, "checkout", "--quiet", "--detach", self.head_sha)
        self.git(later, "fetch", "--quiet", "origin", "main")
        self.git(later, *COMMITTER, *UNSIGNED, "merge", "--quiet", "--no-edit", self.tip_sha)
        merged = self.git(later, "rev-parse", "HEAD")
        self.git(later, "push", "--quiet", "origin", f"{merged}:refs/pull/9/head")
        self.git(self.checkout, "fetch", "--quiet", "origin", "refs/pull/9/head")
        prompt = (
            self.with_diff_base(self.head_sha)
            .replace(f"- Trusted head SHA: {self.head_sha}", f"- Trusted head SHA: {merged}")
            .replace(f"- Trusted base SHA: {self.base_sha}", f"- Trusted base SHA: {self.tip_sha}")
        )

        diff = wrapper.read_change_diff(prompt, str(self.checkout))

        self.assertTrue(diff.startswith(wrapper.FULL_DIFF_NOTE))

    def test_an_empty_agents_folder_left_by_the_run_is_checkout_invalid(self) -> None:
        result, _, _ = self.run_adapter(self.prompt(), during_run="mkdir -p .agents/agents")
        self.assert_refused(result, "checkout_invalid", "left project configuration")

    def test_only_a_base_checkout_line_is_accepted(self) -> None:
        for checkout in (None, "head", "base "):
            with self.subTest(checkout=checkout):
                result, _, _ = self.run_adapter(self.prompt(checkout))
                self.assert_refused(result, "checkout_invalid", "only the base checkout")
                self.assertFalse(self.agy_ran())

    def test_any_other_head_is_refused(self) -> None:
        self.git(self.checkout, "checkout", "--quiet", "--detach", self.head_sha)
        result, _, _ = self.run_adapter(self.prompt())
        self.assert_refused(result, "checkout_invalid", "is the pull request head or contains it")
        self.assertFalse(self.agy_ran())

    def test_project_config_in_the_checkout_is_refused_before_agy_runs(self) -> None:
        hooks = self.checkout / ".agents" / "hooks.json"
        hooks.parent.mkdir()
        hooks.write_text("{}", encoding="utf-8")
        self.git(self.checkout, *COMMITTER, *UNSIGNED, "add", "-f", ".agents/hooks.json")
        self.git(self.checkout, *COMMITTER, *UNSIGNED, "commit", "--quiet", "-m", "hooks")
        # The committed hooks make the checkout a descendant of the base that is not the head.
        result, _, _ = self.run_adapter(self.prompt())

        self.assert_refused(result, "project_config", "project configuration")
        self.assertFalse(self.agy_ran())

    def test_project_config_written_by_the_run_fails_the_run(self) -> None:
        # The clean check runs first and sees the new file; the scan covers a file that git
        # does not report.
        during_run = "mkdir -p .agents && : >.agents/mcp_config.json"
        result, _, _ = self.run_adapter(self.prompt(), during_run)

        self.assert_refused(result, "checkout_invalid", "is not clean")
        self.assertTrue(self.agy_ran())

    def test_a_write_to_an_ignored_file_fails_the_run(self) -> None:
        (self.checkout / ".git" / "info" / "exclude").write_text("ignored.txt\n", encoding="utf-8")
        result, _, _ = self.run_adapter(self.prompt(), "echo x >ignored.txt")

        self.assert_refused(result, "checkout_invalid", "is not clean")
        self.assertTrue(self.agy_ran())

    def test_a_write_to_a_tracked_file_or_a_moved_head_fails_the_run(self) -> None:
        for name, during_run, message in (
            ("untracked file", "echo x >new.txt", "is not clean"),
            ("moved head", "git checkout --quiet --detach HEAD~1", "HEAD"),
        ):
            with self.subTest(name=name):
                self.git(self.checkout, "clean", "-fdq")
                self.git(self.checkout, "checkout", "--quiet", "--detach", self.tip_sha)
                result, _, _ = self.run_adapter(self.prompt(), during_run)
                self.assert_refused(result, "checkout_invalid", message)

    def test_agy_older_than_the_floor_is_refused(self) -> None:
        for version in ("1.5.12", "1.4.99", "0.9.0"):
            with self.subTest(version=version):
                result, _, _ = self.run_adapter(self.prompt(), version=version)
                self.assert_refused(result, "version_unsupported", "or later is required")
        result, _, _ = self.run_adapter(self.prompt(), version="1.5.13")
        self.assertEqual(result["exit_code"], 0, result)

    def test_a_request_of_another_protocol_is_refused_with_status_64(self) -> None:
        request = {"protocol": "autoreview-claude/v1", "prompt": "x", "json_schema": {"a": 1}}
        result, stderr, status = self.run_adapter(self.prompt(), request=request)

        self.assertIsNone(result)
        self.assertEqual(status, wrapper.EXIT_USAGE)
        self.assertIn("envelope is invalid", stderr)
        self.assertFalse(self.agy_ran())


class VersionProbeTests(unittest.TestCase):
    """Pohunek probes the profile program with a bare --version, a private HOME and only PATH."""

    def install_wrapper(self, root: Path, sidecar: str | None, mode: int = 0o600) -> Path:
        fake_binary = root / "fake-agy"
        fake_binary.write_text(
            "#!/bin/sh\n"
            'if [ "$#" -eq 1 ] && [ "$1" = --version ]; then\n'
            "  echo 1.5.17\n"
            # Names only: one dropped token, one dropped prefix, the session identity, one kept.
            "  for name in ${GH_TOKEN+GH_TOKEN} ${AUTOREVIEW_GH_TOKEN+AUTOREVIEW_GH_TOKEN} \\\n"
            "    ${POHUNEK_SESSION_ID+POHUNEK_SESSION_ID} ${POHUNEK_HINT+POHUNEK_HINT}; do\n"
            '    echo "$name" >&2\n'
            "  done\n"
            "  exit 0\n"
            "fi\n"
            'echo "unexpected arguments: $*" >&2\n'
            "exit 2\n",
            encoding="utf-8",
        )
        fake_binary.chmod(0o755)
        installed = root / "bin"
        installed.mkdir(exist_ok=True)
        script = installed / "agy-adapter"
        shutil.copy(ROOT / "agy-adapter", script)
        script.chmod(0o755)
        if sidecar is not None:
            file = Path(str(script) + wrapper.SIDECAR_SUFFIX)
            file.write_text(sidecar.replace("{fake}", str(fake_binary)), encoding="utf-8")
            file.chmod(mode)
        return script

    def run_wrapper(
        self,
        root: Path,
        script: Path,
        arguments: list[str],
        session: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        home = root / "home"
        home.mkdir(exist_ok=True)
        return subprocess.run(
            [str(script), *arguments],
            env={"PATH": os.environ["PATH"], "HOME": str(home), **(session or {})},
            cwd=home,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            check=False,
        )

    def test_bare_version_prints_the_agy_version_with_a_review_run_environment(self) -> None:
        session = {
            "GH_TOKEN": "t",
            "AUTOREVIEW_GH_TOKEN": "t",
            "POHUNEK_SESSION_ID": "s",
            "POHUNEK_HINT": "kept",
        }
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            script = self.install_wrapper(root, "{fake}\n")
            result = self.run_wrapper(root, script, ["--version"], session)

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "1.5.17\n")
        # The fake prints the names it sees; only the kept one reaches the probe.
        self.assertEqual(result.stderr, "POHUNEK_HINT\n")

    def test_missing_or_insecure_path_file_fails_fast(self) -> None:
        for sidecar, mode, message in (
            (None, 0o600, "is missing"),
            ("{fake}\n", 0o666, "writable"),
            ("relative/agy\n", 0o600, "absolute"),
            ("\n", 0o600, "one path"),
        ):
            with self.subTest(sidecar=sidecar, mode=mode):
                with tempfile.TemporaryDirectory() as directory:
                    root = Path(directory)
                    script = self.install_wrapper(root, sidecar, mode)
                    result = self.run_wrapper(root, script, ["--version"])

                self.assertEqual(result.returncode, wrapper.EXIT_USAGE)
                self.assertEqual(result.stdout, "")
                self.assertIn(message, result.stderr)

    def test_launch_argument_must_equal_the_path_file(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            script = self.install_wrapper(root, "{fake}\n")
            result = self.run_wrapper(root, script, ["/usr/bin/true", "262144"])

        self.assertEqual(result.returncode, wrapper.EXIT_USAGE)
        self.assertIn("differs", result.stderr)

    def test_profile_arguments_are_checked_before_the_input_is_read(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            script = self.install_wrapper(root, "{fake}\n")
            result = self.run_wrapper(
                root, script, [str(root / "fake-agy"), "262144", "--mode", "auto"]
            )

        self.assertEqual(result.returncode, wrapper.EXIT_USAGE)
        self.assertIn("--model and one --effort", result.stderr)


class ProfileInstallerTests(unittest.TestCase):
    def render(self, source_text: str, effort: str = "high", model: str = "Gemini 3 Pro") -> str:
        with tempfile.TemporaryDirectory() as directory:
            source = Path(directory) / "source.toml"
            source.write_text(source_text, encoding="utf-8")
            source.chmod(0o600)
            return installer.render_profile(
                source,
                Path("/opt/autoreview/bin/agy-adapter"),
                Path("/usr/bin/agy"),
                262144,
                model,
                effort,
                "no-detection",
            )

    def test_copies_otel_environment_only_and_disables_resume(self) -> None:
        report = io.StringIO()
        with contextlib.redirect_stderr(report):
            rendered = self.render(
                'base = "agy"\n'
                'args = ["--model", "old"]\n'
                "[env]\n"
                'OTEL_EXPORTER_OTLP_ENDPOINT = "https://collector.invalid/otlp"\n'
                'GH_TOKEN = "t"\n'
                'GEMINI_API_KEY = "k"\n'
            )
        profile = tomllib.loads(rendered)

        self.assertEqual(profile["base"], "agy")
        self.assertEqual(profile["program"], "/opt/autoreview/bin/agy-adapter")
        self.assertEqual(
            profile["args"],
            ["/usr/bin/agy", "262144", "--model", "Gemini 3 Pro", "--effort", "high"],
        )
        self.assertEqual(
            profile["env"], {"OTEL_EXPORTER_OTLP_ENDPOINT": "https://collector.invalid/otlp"}
        )
        # Names only, never values.
        self.assertEqual(
            report.getvalue(), "dropped environment keys of the base profile: GEMINI_API_KEY, GH_TOKEN\n"
        )
        self.assertFalse(profile["resume"]["resumable"])

    def test_refuses_source_arguments_the_wrapper_does_not_accept(self) -> None:
        for argument in ('"--mode", "auto"', '"--dangerously-skip-permissions"', '"--settings", "{}"', '"--add-dir", "/"', '"-p"', '"--model"'):
            with self.subTest(argument=argument):
                with self.assertRaises(ValueError):
                    self.render(f'base = "agy"\nargs = [{argument}]\n')

    def test_refuses_another_base_and_invalid_values(self) -> None:
        with self.assertRaisesRegex(ValueError, "agy base runtime"):
            self.render('base = "claude"\n')
        with self.assertRaisesRegex(ValueError, "effort level is invalid"):
            self.render('base = "agy"\n', effort="ultra")
        for model in ("", "-x", "a;b", "x" * 101):
            with self.subTest(model=model):
                with self.assertRaisesRegex(ValueError, "model name is invalid"):
                    self.render('base = "agy"\n', model=model)

    def test_renders_the_profile_that_profiles_install_writes(self) -> None:
        # `autoreview profiles install` writes these files under its own first line, and its
        # Rust test compares them with the same golden files.
        digest = "sha256:" + "0123456789abcdef" * 4
        with tempfile.TemporaryDirectory() as directory:
            source = Path(directory) / "source.toml"
            source.write_text(
                'base = "agy"\n'
                f'package = "pohunek.runtime.agy"\ndigest = "{digest}"\n',
                encoding="utf-8",
            )
            source.chmod(0o600)
            rendered = installer.render_profile(
                source,
                Path(
                    "/home/review/.local/share/autoreview/adapters/autoreview-gemini/"
                    "agy-adapter"
                ),
                Path("/usr/local/bin/agy"),
                1048576,
                "Gemini 3 Pro",
                "high",
                "autoreview-gemini",
            )
        tests = Path(__file__).resolve().parent
        golden = (tests / "installed-profile.toml").read_text(encoding="utf-8")
        self.assertEqual(rendered.split("\n", 1)[1], golden)
        manifest = (tests / "installed-manifest.toml").read_text(encoding="utf-8")
        self.assertEqual(installer.MANIFEST_CONTENT, manifest)


if __name__ == "__main__":
    unittest.main()
