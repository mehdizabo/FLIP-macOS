"""Process lifecycle for mesh-studio and the backends it launches.

Every backend process (TripoSR, photogrammetry, Blender, Real-ESRGAN,
CurioMesh) runs in its own session and process group, is registered with a
:class:`ProcessSupervisor`, and is only ever signalled through the group this
process created -- never through the CLI's own group, the shell's, or an
unrelated one.

Three shutdown paths are covered:

* **normal cancel** (SIGTERM, SIGINT or SIGHUP reaching the CLI):
  :func:`shutdown_guard` installs handlers that terminate the registered
  groups, wait a grace period, SIGKILL the survivors, and finally let the
  signal take its default course (so the exit status is unchanged).
* **the interface disappears without cancelling** (the SwiftUI app is killed
  or crashes): the guard watches ``MESH_STUDIO_OWNER_PID`` and turns the
  owner's death into a SIGTERM to itself, which follows the same path.
* **the CLI itself dies abruptly** (SIGKILL, crash): a process cannot trap
  SIGKILL, so a detached reaper process receives the group ids through a
  pipe and, when the pipe closes because the supervisor is gone, terminates
  them. This is best effort: if the reaper is killed too, or the machine
  loses power, nothing can clean up.

Normal CLI behaviour is unchanged: the same stdout, stderr and exit codes are
returned by :meth:`ProcessSupervisor.run`, and no signal handler is installed
unless :func:`shutdown_guard` is active.

The kill of a group is inherently racy against pid reuse, like in every
shell: a group id is only signalled while this process knows it is alive
(freshly created, or still containing a descendant), which keeps the window
practically unreachable.
"""

from __future__ import annotations

import atexit
import contextlib
import os
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import Callable, Iterator, Mapping, Sequence

__all__ = [
    "DEFAULT_GRACE_SECONDS",
    "OWNER_ENV_VAR",
    "ProcessSupervisor",
    "run",
    "run_streaming",
    "shutdown_guard",
    "supervisor",
]

#: Seconds a child group gets to exit on SIGTERM before SIGKILL.
DEFAULT_GRACE_SECONDS = 5.0
#: Seconds to wait for the groups to disappear after SIGKILL.
KILL_WAIT_SECONDS = 2.0
#: Environment variable with the pid of the interface that owns this CLI.
OWNER_ENV_VAR = "MESH_STUDIO_OWNER_PID"
#: How often the owner watchdog checks that the interface is still alive.
OWNER_POLL_SECONDS = 0.5

_POLL_STEP = 0.05
_REAPER_FLAG = "--reaper"
_HANDLED_SIGNALS = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)


# ---------------------------------------------------------------------------
# Process group helpers


def _group_alive(pgid: int) -> bool:
    """True when at least one process still belongs to ``pgid``."""

    if pgid <= 1:
        return False
    try:
        os.killpg(pgid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def _pid_alive(pid: int) -> bool:
    if pid <= 1:
        return False
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def _signal_group(pgid: int, signum: int) -> None:
    """Send ``signum`` to ``pgid``, never to our own group or pid 0/1."""

    if pgid <= 1 or pgid == os.getpgrp():
        return
    try:
        os.killpg(pgid, signum)
    except (ProcessLookupError, PermissionError):
        pass


def _wait_groups(groups: Sequence[int], deadline_seconds: float) -> list[int]:
    """Return the groups still alive when the deadline expires."""

    deadline = time.monotonic() + max(0.0, deadline_seconds)
    pending = [pgid for pgid in groups if _group_alive(pgid)]
    while pending:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            break
        time.sleep(min(_POLL_STEP, remaining))
        pending = [pgid for pgid in pending if _group_alive(pgid)]
    return pending


def _terminate_groups(groups: Sequence[int], grace: float) -> list[int]:
    """SIGTERM, wait, then SIGKILL the given groups. Returns the survivors."""

    targets = [pgid for pgid in dict.fromkeys(groups) if _group_alive(pgid)]
    if not targets:
        return []
    for pgid in targets:
        _signal_group(pgid, signal.SIGTERM)
    survivors = _wait_groups(targets, grace)
    if survivors:
        for pgid in survivors:
            _signal_group(pgid, signal.SIGKILL)
        survivors = _wait_groups(survivors, KILL_WAIT_SECONDS)
    return survivors


# ---------------------------------------------------------------------------
# Supervisor


class ProcessSupervisor:
    """Track the process groups launched by this process and kill them.

    Each child is started with ``start_new_session=True``, so its pid is also
    its process group id and every descendant stays in that group unless it
    deliberately daemonizes.
    """

    def __init__(self, grace: float = DEFAULT_GRACE_SECONDS) -> None:
        self.grace = grace
        # RLock: a signal handler can run while the main thread holds it.
        self._lock = threading.RLock()
        self._groups: set[int] = set()
        self._reaper: subprocess.Popen | None = None

    # -- launching ---------------------------------------------------------

    def run(
        self,
        argv: Sequence[str],
        *,
        cwd: Path | str | None = None,
        timeout: float | None = None,
        capture_output: bool = True,
        text: bool = True,
        env: Mapping[str, str] | None = None,
    ) -> subprocess.CompletedProcess:
        """Run ``argv`` in a supervised group, like :func:`subprocess.run`.

        Returns a :class:`subprocess.CompletedProcess`; a non-zero exit code
        is reported, not raised. :class:`subprocess.TimeoutExpired` is raised
        after the whole group has been killed.
        """

        command = [os.fspath(part) for part in argv]
        stdout = subprocess.PIPE if capture_output else None
        stderr = subprocess.PIPE if capture_output else None
        with self._lock:
            self._prune()
            process = subprocess.Popen(
                command,
                cwd=None if cwd is None else os.fspath(cwd),
                stdout=stdout,
                stderr=stderr,
                text=text,
                errors="replace" if text else None,
                env=None if env is None else dict(env),
                start_new_session=True,
                close_fds=True,
            )
            self._groups.add(process.pid)
            self._report(process.pid)
        try:
            try:
                out, err = process.communicate(timeout=timeout)
            except BaseException:
                _terminate_groups([process.pid], self.grace)
                try:
                    process.communicate()
                except Exception:  # noqa: BLE001 - reaping is best effort
                    pass
                raise
        finally:
            with self._lock:
                # Keep the group registered when the leader is gone but a
                # descendant is still alive: it must be cleaned at shutdown.
                if not _group_alive(process.pid):
                    self._groups.discard(process.pid)
        return subprocess.CompletedProcess(
            command, process.returncode, out, err
        )

    def run_streaming(
        self,
        argv: Sequence[str],
        *,
        cwd: Path | str | None = None,
        on_stderr_line: Callable[[str], None] | None = None,
        env: Mapping[str, str] | None = None,
    ) -> subprocess.CompletedProcess:
        """Run ``argv`` in a supervised group, streaming stderr lines.

        Behaves like :meth:`run` (same group registration and same kill on
        cancellation), but stderr is read line by line and each line is passed
        to ``on_stderr_line`` as it arrives. stdout is drained on a separate
        thread so a chatty child can never deadlock on a full pipe. The
        returned ``CompletedProcess`` carries the full captured stdout/stderr,
        so callers keep the diagnostics they had with :meth:`run`.
        """

        command = [os.fspath(part) for part in argv]
        with self._lock:
            self._prune()
            process = subprocess.Popen(
                command,
                cwd=None if cwd is None else os.fspath(cwd),
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                errors="replace",
                bufsize=1,
                env=None if env is None else dict(env),
                start_new_session=True,
                close_fds=True,
            )
            self._groups.add(process.pid)
            self._report(process.pid)

        stdout_chunks: list[str] = []

        def drain_stdout() -> None:
            stream = process.stdout
            if stream is None:
                return
            try:
                for line in stream:
                    stdout_chunks.append(line)
            except (OSError, ValueError):
                pass

        reader = threading.Thread(
            target=drain_stdout, name="mesh-studio-stdout-drain", daemon=True
        )
        reader.start()
        stderr_chunks: list[str] = []
        try:
            try:
                if process.stderr is not None:
                    for line in process.stderr:
                        stderr_chunks.append(line)
                        if on_stderr_line is not None:
                            on_stderr_line(line.rstrip("\r\n"))
                process.wait()
            except BaseException:
                _terminate_groups([process.pid], self.grace)
                try:
                    process.wait(timeout=self.grace + KILL_WAIT_SECONDS)
                except subprocess.TimeoutExpired:
                    process.kill()
                    with contextlib.suppress(OSError):
                        process.wait(timeout=KILL_WAIT_SECONDS)
                raise
        finally:
            reader.join(timeout=KILL_WAIT_SECONDS)
            for stream in (process.stdout, process.stderr):
                if stream is not None:
                    with contextlib.suppress(OSError, ValueError):
                        stream.close()
            with self._lock:
                if not _group_alive(process.pid):
                    self._groups.discard(process.pid)
        return subprocess.CompletedProcess(
            command, process.returncode, "".join(stdout_chunks), "".join(stderr_chunks)
        )

    # -- termination -------------------------------------------------------

    def terminate_all(self, grace: float | None = None) -> list[int]:
        """Terminate every registered group; returns the unreaped survivors."""

        with self._lock:
            groups = sorted(self._groups)
        if not groups:
            return []
        survivors = _terminate_groups(
            groups, self.grace if grace is None else grace
        )
        with self._lock:
            self._groups = {pgid for pgid in self._groups if _group_alive(pgid)}
        return survivors

    def close(self, wait: float = 0.0) -> None:
        """Terminate leftovers and stop the reaper (idempotent)."""

        self.terminate_all()
        with self._lock:
            reaper = self._reaper
            self._reaper = None
        if reaper is None:
            return
        try:
            if reaper.stdin is not None and not reaper.stdin.closed:
                reaper.stdin.close()
        except OSError:
            pass
        if wait:
            try:
                reaper.wait(timeout=wait)
            except subprocess.TimeoutExpired:
                reaper.kill()
                try:
                    reaper.wait(timeout=wait)
                except subprocess.TimeoutExpired:
                    pass

    # -- reaper ------------------------------------------------------------

    def _prune(self) -> None:
        self._groups = {pgid for pgid in self._groups if _group_alive(pgid)}

    def _report(self, pgid: int) -> None:
        """Tell the reaper about a group (so a SIGKILLed CLI still cleans up)."""

        if self._reaper is None or self._reaper.poll() is not None:
            self._start_reaper()
        reaper = self._reaper
        if reaper is None or reaper.stdin is None:
            return
        try:
            reaper.stdin.write(f"{pgid}\n".encode("ascii"))
            reaper.stdin.flush()
        except (BrokenPipeError, OSError, ValueError):
            self._reaper = None

    def _start_reaper(self) -> None:
        package_root = str(Path(__file__).resolve().parent.parent)
        environment = dict(os.environ)
        current = environment.get("PYTHONPATH", "")
        environment["PYTHONPATH"] = (
            package_root if not current else package_root + os.pathsep + current
        )
        try:
            self._reaper = subprocess.Popen(
                [
                    sys.executable,
                    "-m",
                    "mesh_studio.lifecycle",
                    _REAPER_FLAG,
                    str(self.grace),
                ],
                stdin=subprocess.PIPE,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                start_new_session=True,
                close_fds=True,
                env=environment,
            )
        except OSError:
            self._reaper = None


# ---------------------------------------------------------------------------
# Reaper: survives the supervisor and cleans up after its abrupt death


def _reaper_main(arguments: Sequence[str]) -> int:
    grace = DEFAULT_GRACE_SECONDS
    if arguments:
        try:
            grace = float(arguments[0])
        except ValueError:
            pass
    groups: list[int] = []
    for line in sys.stdin:
        line = line.strip()
        if line.isdigit():
            groups.append(int(line))
    # stdin reached EOF: the supervisor is gone (closed the pipe or died).
    _terminate_groups(groups, grace)
    return 0


# ---------------------------------------------------------------------------
# Signal handling


def _restore(signum: int, old: object) -> None:
    """Put back a signal disposition previously returned by getsignal()."""

    try:
        if callable(old) or isinstance(old, int) or old is None:
            signal.signal(signum, old)  # type: ignore[arg-type]
        else:
            signal.signal(signum, signal.SIG_DFL)
    except (OSError, ValueError):
        signal.signal(signum, signal.SIG_DFL)


def _die(signum: int, previous: Mapping[int, object]) -> None:
    """Restore the original disposition and re-raise ``signum``."""

    old = previous.get(signum)
    if old is None or old is signal.SIG_IGN:
        old = signal.SIG_DFL
    if signum == signal.SIGINT and not callable(old):
        old = signal.default_int_handler
    _restore(signum, old)
    os.kill(os.getpid(), signum)


def _make_handler(grace: float, previous: Mapping[int, object]):
    active = False

    def handler(signum, frame) -> None:
        nonlocal active
        if active:
            _die(signum, previous)
            return
        active = True
        try:
            supervisor().terminate_all(grace)
        finally:
            _die(signum, previous)

    return handler


def _guard_owner(owner_pid: int, stop: threading.Event) -> None:
    """Turn the disappearance of the owning interface into a SIGTERM."""

    while not stop.wait(OWNER_POLL_SECONDS):
        if not _pid_alive(owner_pid):
            if not stop.is_set():
                os.kill(os.getpid(), signal.SIGTERM)
            return


def _owner_from_env() -> int | None:
    raw = os.environ.get(OWNER_ENV_VAR, "").strip()
    if not raw:
        return None
    try:
        pid = int(raw)
    except ValueError:
        return None
    if pid <= 1 or pid == os.getpid():
        return None
    return pid


@contextlib.contextmanager
def shutdown_guard(
    owner_pid: int | None = None, grace: float | None = None
) -> Iterator[ProcessSupervisor]:
    """Install shutdown handling for the duration of a CLI run.

    On SIGTERM/SIGINT/SIGHUP the child groups are cleaned up before the
    signal keeps its usual effect. When ``owner_pid`` (default: the
    ``MESH_STUDIO_OWNER_PID`` environment variable) dies, the CLI terminates
    itself with SIGTERM, which runs the same cleanup.
    """

    sup = supervisor()
    effective_grace = sup.grace if grace is None else grace
    owner = owner_pid if owner_pid is not None else _owner_from_env()
    stop = threading.Event()
    previous: dict[int, object] = {}
    thread: threading.Thread | None = None

    if threading.current_thread() is threading.main_thread():
        handler = _make_handler(effective_grace, previous)
        for signum in _HANDLED_SIGNALS:
            previous[signum] = signal.getsignal(signum)
            signal.signal(signum, handler)

    if owner is not None:
        thread = threading.Thread(
            target=_guard_owner,
            args=(owner, stop),
            name="mesh-studio-owner-watch",
            daemon=True,
        )
        thread.start()

    try:
        yield sup
    finally:
        stop.set()
        if thread is not None:
            thread.join(timeout=OWNER_POLL_SECONDS + 1.0)
        for signum, old in previous.items():
            _restore(signum, old)


# ---------------------------------------------------------------------------
# Module-level supervisor used by the pipeline


_GLOBAL: ProcessSupervisor | None = None
_GLOBAL_LOCK = threading.Lock()


def supervisor() -> ProcessSupervisor:
    """Return the process-wide supervisor, creating it on first use."""

    global _GLOBAL
    with _GLOBAL_LOCK:
        if _GLOBAL is None:
            _GLOBAL = ProcessSupervisor()
            atexit.register(_GLOBAL.close)
        return _GLOBAL


def run(
    argv: Sequence[str],
    *,
    cwd: Path | str | None = None,
    timeout: float | None = None,
    capture_output: bool = True,
    text: bool = True,
    env: Mapping[str, str] | None = None,
) -> subprocess.CompletedProcess:
    """Run a command in a supervised group (see :meth:`ProcessSupervisor.run`)."""

    return supervisor().run(
        argv,
        cwd=cwd,
        timeout=timeout,
        capture_output=capture_output,
        text=text,
        env=env,
    )


def run_streaming(
    argv: Sequence[str],
    *,
    cwd: Path | str | None = None,
    on_stderr_line: Callable[[str], None] | None = None,
    env: Mapping[str, str] | None = None,
) -> subprocess.CompletedProcess:
    """Run a command in a supervised group, streaming stderr lines.

    See :meth:`ProcessSupervisor.run_streaming`.
    """

    return supervisor().run_streaming(
        argv,
        cwd=cwd,
        on_stderr_line=on_stderr_line,
        env=env,
    )


def main(argv: Sequence[str] | None = None) -> int:
    arguments = list(sys.argv[1:] if argv is None else argv)
    if arguments and arguments[0] == _REAPER_FLAG:
        return _reaper_main(arguments[1:])
    print(
        "mesh_studio.lifecycle: internal process helper; use `python -m mesh_studio`",
        file=sys.stderr,
    )
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
