"""Lifecycle tests: real subprocesses, process groups and shutdown deadlines.

No model inference and no downloads: the "backend" is a small Python script
that spawns a descendant and sleeps, so the cleanup of the whole tree can be
observed from the outside.
"""

from __future__ import annotations

import os
import signal
import subprocess
import sys
import tempfile
import textwrap
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

from mesh_studio import lifecycle

TOOL_ROOT = Path(__file__).resolve().parent.parent
DEADLINE = 10.0
GRACE = 1.0

#: Fake backend: spawns a grandchild in its own process group, reports both
#: pids, then either sleeps ("hold") or exits ("exit"), leaving the
#: grandchild behind.
BACKEND = textwrap.dedent(
    """
    import os
    import subprocess
    import sys
    import time

    pids_file, mode = sys.argv[1], sys.argv[2]
    grandchild = subprocess.Popen(
        [sys.executable, "-c", "import time; time.sleep(120)"],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    with open(pids_file, "w", encoding="utf-8") as handle:
        handle.write(f"{os.getpid()} {grandchild.pid}\\n")
    if mode == "hold":
        time.sleep(120)
    """
)

#: Fake CLI: runs the backend through the lifecycle, with or without the
#: shutdown guard (the guard is what installs the signal handlers).
SUPERVISOR = textwrap.dedent(
    """
    import sys

    from mesh_studio import lifecycle

    mode, pids_file, backend = sys.argv[1], sys.argv[2], sys.argv[3]
    lifecycle.supervisor().grace = float(sys.argv[4])
    command = [sys.executable, backend, pids_file, "hold"]
    if mode == "guard":
        with lifecycle.shutdown_guard():
            lifecycle.run(command)
    else:
        lifecycle.run(command)
    """
)


def pid_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def wait_for(predicate, deadline: float = DEADLINE) -> bool:
    """Poll ``predicate`` until it is true or the deadline expires."""

    end = time.monotonic() + deadline
    while time.monotonic() < end:
        if predicate():
            return True
        time.sleep(0.05)
    return bool(predicate())


def both_gone(*pids: int) -> bool:
    return all(not pid_alive(pid) for pid in pids)


class LifecycleTestCase(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.tmp = Path(self._tmp.name)
        self.pids_file = self.tmp / "pids.txt"
        self.backend = self.tmp / "backend.py"
        self.backend.write_text(BACKEND, encoding="utf-8")
        self.supervisor_script = self.tmp / "supervisor.py"
        self.supervisor_script.write_text(SUPERVISOR, encoding="utf-8")

    # -- helpers -----------------------------------------------------------

    def track(self, process: subprocess.Popen) -> subprocess.Popen:
        """Make sure a process is killed and reaped even when a test fails."""

        def cleanup() -> None:
            if process.poll() is None:
                process.kill()
            try:
                process.wait(timeout=DEADLINE)
            except subprocess.TimeoutExpired:
                pass

        self.addCleanup(cleanup)
        return process

    def environment(self, **extra: str | int) -> dict[str, str]:
        environment = dict(os.environ)
        root = str(TOOL_ROOT)
        current = environment.get("PYTHONPATH", "")
        environment["PYTHONPATH"] = root if not current else root + os.pathsep + current
        environment.update({key: str(value) for key, value in extra.items()})
        return environment

    def start_supervisor(
        self, mode: str = "guard", **extra: str | int
    ) -> subprocess.Popen:
        return self.track(
            subprocess.Popen(
                [
                    sys.executable,
                    str(self.supervisor_script),
                    mode,
                    str(self.pids_file),
                    str(self.backend),
                    str(GRACE),
                ],
                cwd=str(TOOL_ROOT),
                env=self.environment(**extra),
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
        )

    def read_pids(self) -> tuple[int, int]:
        found: dict[str, tuple[int, int]] = {}

        def ready() -> bool:
            try:
                fields = self.pids_file.read_text(encoding="utf-8").split()
            except FileNotFoundError:
                return False
            if len(fields) != 2:
                return False
            found["pids"] = (int(fields[0]), int(fields[1]))
            return True

        self.assertTrue(wait_for(ready), "the backend did not report its pids")
        return found["pids"]

    # -- normal cancel -----------------------------------------------------

    def test_sigterm_cleans_backend_and_descendant(self) -> None:
        supervisor = self.start_supervisor()
        child, grandchild = self.read_pids()
        self.assertTrue(pid_alive(child))
        self.assertTrue(pid_alive(grandchild))

        os.kill(supervisor.pid, signal.SIGTERM)

        self.assertEqual(supervisor.wait(timeout=DEADLINE), -signal.SIGTERM)
        self.assertTrue(
            wait_for(lambda: both_gone(child, grandchild)),
            "backend or descendant survived the SIGTERM cleanup",
        )

    def test_sigterm_exit_status_is_the_conventional_one(self) -> None:
        supervisor = self.start_supervisor()
        self.read_pids()
        os.kill(supervisor.pid, signal.SIGTERM)
        supervisor.wait(timeout=DEADLINE)
        self.assertEqual(supervisor.returncode, -signal.SIGTERM)

    # -- abrupt death of the supervisor ------------------------------------

    def test_sigkill_of_supervisor_cleans_descendants_through_reaper(self) -> None:
        # The supervisor cannot trap SIGKILL: the detached reaper does it.
        supervisor = self.start_supervisor()
        child, grandchild = self.read_pids()

        os.kill(supervisor.pid, signal.SIGKILL)
        supervisor.wait(timeout=DEADLINE)

        self.assertTrue(
            wait_for(lambda: both_gone(child, grandchild)),
            "the reaper did not clean the groups after the supervisor SIGKILL",
        )

    # -- interface disappearance -------------------------------------------

    def test_owner_disappearance_stops_the_run(self) -> None:
        owner = self.track(
            subprocess.Popen([sys.executable, "-c", "import time; time.sleep(120)"])
        )
        supervisor = self.start_supervisor(**{lifecycle.OWNER_ENV_VAR: owner.pid})
        child, grandchild = self.read_pids()

        owner.kill()
        owner.wait(timeout=DEADLINE)

        self.assertEqual(supervisor.wait(timeout=DEADLINE), -signal.SIGTERM)
        self.assertTrue(
            wait_for(lambda: both_gone(child, grandchild)),
            "backend or descendant survived the owner disappearance",
        )

    # -- in-process behaviour ----------------------------------------------

    def test_terminate_all_spares_unrelated_processes(self) -> None:
        supervisor = lifecycle.ProcessSupervisor(grace=GRACE)
        self.addCleanup(supervisor.close, DEADLINE)
        outcome: dict[str, subprocess.CompletedProcess] = {}

        def target() -> None:
            outcome["run"] = supervisor.run(
                [sys.executable, str(self.backend), str(self.pids_file), "hold"]
            )

        thread = threading.Thread(target=target)
        thread.start()
        child, grandchild = self.read_pids()
        unrelated = self.track(
            subprocess.Popen([sys.executable, "-c", "import time; time.sleep(120)"])
        )

        survivors = supervisor.terminate_all()
        thread.join(DEADLINE)

        self.assertFalse(thread.is_alive())
        self.assertEqual(survivors, [])
        self.assertEqual(outcome["run"].returncode, -signal.SIGTERM)
        self.assertTrue(wait_for(lambda: both_gone(child, grandchild)))
        self.assertTrue(pid_alive(unrelated.pid), "unrelated process was signalled")

    def test_timeout_kills_the_whole_group(self) -> None:
        supervisor = lifecycle.ProcessSupervisor(grace=0.5)
        self.addCleanup(supervisor.close, DEADLINE)
        with self.assertRaises(subprocess.TimeoutExpired):
            supervisor.run(
                [sys.executable, str(self.backend), str(self.pids_file), "hold"],
                timeout=1.0,
            )
        child, grandchild = self.read_pids()
        self.assertTrue(
            wait_for(lambda: both_gone(child, grandchild)),
            "timeout left the backend tree running",
        )

    def test_descendant_of_a_finished_backend_is_cleaned_at_shutdown(self) -> None:
        supervisor = lifecycle.ProcessSupervisor(grace=GRACE)
        self.addCleanup(supervisor.close, DEADLINE)
        completed = supervisor.run(
            [sys.executable, str(self.backend), str(self.pids_file), "exit"]
        )
        self.assertEqual(completed.returncode, 0)
        child, grandchild = self.read_pids()
        self.assertTrue(wait_for(lambda: not pid_alive(child)))
        self.assertTrue(pid_alive(grandchild), "the fixture descendant exited too soon")

        survivors = supervisor.terminate_all()

        self.assertEqual(survivors, [])
        self.assertTrue(
            wait_for(lambda: not pid_alive(grandchild)),
            "a descendant of an exited backend was left running",
        )

    def test_run_preserves_output_and_exit_status(self) -> None:
        supervisor = lifecycle.ProcessSupervisor()
        self.addCleanup(supervisor.close, DEADLINE)
        completed = supervisor.run(
            [
                sys.executable,
                "-c",
                "import sys; print('ok'); sys.stderr.write('note')",
            ]
        )
        self.assertEqual(completed.returncode, 0)
        self.assertEqual(completed.stdout.strip(), "ok")
        self.assertEqual(completed.stderr.strip(), "note")

    def test_nonzero_exit_is_reported_not_raised(self) -> None:
        supervisor = lifecycle.ProcessSupervisor()
        self.addCleanup(supervisor.close, DEADLINE)
        completed = supervisor.run(
            [sys.executable, "-c", "import sys; sys.stderr.write('boom'); sys.exit(3)"]
        )
        self.assertEqual(completed.returncode, 3)
        self.assertIn("boom", completed.stderr)

    # -- guard bookkeeping --------------------------------------------------

    def test_guard_restores_the_previous_handlers(self) -> None:
        before = {
            signum: signal.getsignal(signum)
            for signum in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)
        }
        with mock.patch.dict(os.environ, {lifecycle.OWNER_ENV_VAR: ""}):
            with lifecycle.shutdown_guard():
                self.assertNotEqual(signal.getsignal(signal.SIGTERM), before[signal.SIGTERM])
        for signum, handler in before.items():
            self.assertEqual(signal.getsignal(signum), handler)

    def test_owner_pid_comes_from_the_environment(self) -> None:
        with mock.patch.dict(os.environ, {lifecycle.OWNER_ENV_VAR: "12345"}):
            self.assertEqual(lifecycle._owner_from_env(), 12345)
        with mock.patch.dict(os.environ, {lifecycle.OWNER_ENV_VAR: "not-a-pid"}):
            self.assertIsNone(lifecycle._owner_from_env())
        with mock.patch.dict(os.environ, {lifecycle.OWNER_ENV_VAR: ""}):
            self.assertIsNone(lifecycle._owner_from_env())

    def test_module_main_without_reaper_flag_is_a_usage_error(self) -> None:
        with mock.patch("sys.stderr"):
            self.assertEqual(lifecycle.main([]), 2)


if __name__ == "__main__":
    unittest.main()