#!/usr/bin/env python3
"""Tests of the check itself, with a stand-in for Kiro CLI: no login, no model, no network."""

import fcntl
import os
import pathlib
import signal
import subprocess
import sys
import tempfile
import time
import unittest

sys.dont_write_bytecode = True  # Keeps the repository clean.
import check  # noqa: E402
import kiro  # noqa: E402
import one_process  # noqa: E402

CHECK = pathlib.Path(__file__).resolve().parent / "check.py"
STAND_IN = """#!/bin/sh
echo "$1" >> "$HOME/started"
case "$1 $MODE" in
"mcp logged-out") echo "error: You are not logged in, please log in with kiro-cli login" ;;
"mcp "*) echo check-stdio check-http check-literal check-localhost check-plugin ;;
"acp writes") mkdir -p "$HOME/.kiro/settings"; echo mine > "$HOME/.kiro/settings/new" ;;
"acp "*) sleep 60 ;;
esac
"""


class StandIn(unittest.TestCase):
    """Runs of the whole script, with a home directory of the test."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = pathlib.Path(directory.name).resolve()
        self.home = self.root / "home"
        self.home.mkdir()
        self.binary = self.root / "kiro-cli"
        check.write(self.binary, STAND_IN, 0o700)

    def start(self, mode, *options, binary=None):
        # The stand-in gets only what the check passes on, so its mode is part of the file.
        check.write(self.binary, STAND_IN.replace("$MODE", mode), 0o700)
        return subprocess.Popen(
            [sys.executable, CHECK, "--attach", "true", "--work", self.root / "work", *options,
             f"kiro={binary or self.binary}"],
            env={**os.environ, "HOME": str(self.home)}, text=True,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        )

    def started(self):
        file = self.home / "started"
        return file.read_text().split() if file.exists() else []

    def test_nobody_is_logged_in(self):
        run = self.start("logged-out", "--stored-login", "kiro")
        text = run.communicate(timeout=60)[0]
        self.assertEqual(run.returncode, 1, text)
        self.assertIn("configuration is read: FAIL nobody is logged in", text)
        self.assertNotIn("chat", self.started())
        self.assertIn("your own configuration of Kiro: unchanged", text)
        self.assertFalse((self.root / "work/kiro/home/.kiro").exists())

    def test_an_interrupt_ends_the_run_and_asks_no_model(self):
        for number in check.SIGNALS:
            if signal.getsignal(number) == signal.SIG_IGN:
                continue  # The script inherits that, as with nohup.
            with self.subTest(signal=number):
                (self.home / "started").unlink(missing_ok=True)
                run = self.start("hangs", "--stored-login", "kiro")
                deadline = time.monotonic() + 30
                while "acp" not in self.started() and time.monotonic() < deadline:
                    time.sleep(0.1)
                run.send_signal(number)
                text = run.communicate(timeout=20)[0]
                self.assertEqual(run.returncode, 1, text)
                self.assertIn("5 questions, which cost credits", text)
                self.assertIn("stopped, so no point is shown", text)
                self.assertIn("your own configuration of Kiro: unchanged", text)
                self.assertEqual(self.started(), ["--version", "mcp", "acp"])
                mark = f"{check.MARK}={self.root}/work/kiro"
                self.assertEqual(check.marked_processes(mark), [])
                (self.root / "work").rename(self.root / f"work-{number}")

    def test_a_crash_does_not_hide_the_comparison(self):
        run = self.start("", "--stored-login", "kiro", "--no-model", binary=self.root / "absent")
        text = run.communicate(timeout=60)[0]
        self.assertEqual(run.returncode, 1, text)
        self.assertIn("FAIL FileNotFoundError", text)
        self.assertNotIn("cost credits", text)
        self.assertIn("your own configuration of Kiro: unchanged", text)

    def test_a_change_of_the_users_configuration_fails(self):
        run = self.start("writes", "--stored-login", "kiro", "--no-model")
        text = run.communicate(timeout=90)[0]
        self.assertEqual(run.returncode, 1, text)
        self.assertRegex(text, r"your own configuration of Kiro: FAIL .*settings/new")
        self.assertIn("mcp.json with comments: FAIL Kiro did not accept initialize", text)
        self.assertNotIn("chat", self.started())

    def test_no_model_is_refused_with_a_key(self):
        run = self.start("", "--login", "kiro", "--no-model")
        self.assertIn("--no-model needs --stored-login", run.communicate(timeout=60)[0])
        self.assertEqual(run.returncode, 2)
        self.assertEqual(self.started(), [])


class OneProcess(unittest.TestCase):
    def test_the_lock_of_a_run_is_seen_until_its_last_process_ends(self):
        with tempfile.TemporaryDirectory() as directory:
            descriptor = os.open(directory, os.O_RDONLY)
            fcntl.flock(descriptor, fcntl.LOCK_EX)
            holder = subprocess.Popen(["/bin/sleep", "60"], pass_fds=[descriptor])
            os.close(descriptor)
            self.assertTrue(one_process.is_locked(directory))
            holder.kill()
            holder.wait()
            self.assertFalse(one_process.is_locked(directory))

    def test_only_some_harnesses_can_be_run(self):
        with tempfile.TemporaryDirectory() as directory:
            work = pathlib.Path(directory) / "work"
            done = subprocess.run(
                [sys.executable, CHECK, "--run", "true", "--work", work, "omp=true"],
                text=True, stderr=subprocess.PIPE,
            )
            self.assertEqual(done.returncode, 2)
            self.assertIn("--run is for claude-code", done.stderr)
            self.assertFalse(work.exists())


class Points(unittest.TestCase):
    def test_a_refusal_needs_a_denied_call_that_did_not_run(self):
        answers = {
            kiro.Answer(ran=False, right=False, denied=True): "ok",
            kiro.Answer(ran=False, right=False, denied=False): "not seen: a call that was denied",
            # The server got the call, although the model did not give its word.
            kiro.Answer(ran=True, right=False, denied=True): "FAIL it ran",
        }
        for answer, outcome in answers.items():
            self.assertEqual(kiro.refused(answer), outcome, answer)

    def test_only_empty_directories_are_removed(self):
        with tempfile.TemporaryDirectory() as directory:
            empty, used = (pathlib.Path(directory) / name for name in ("empty", "used"))
            for place in (empty, used):
                (place / "models").mkdir(parents=True)
            (used / "models/file").touch()
            kiro.remove_empty([empty, used])
            self.assertFalse(empty.exists())
            self.assertTrue((used / "models/file").exists())


if __name__ == "__main__":
    unittest.main()
