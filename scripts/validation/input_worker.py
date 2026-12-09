"""Bounded subprocess boundary around fatal-capable native window input."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

from lifecycle_gate import run
from runtime_evidence import digest, snapshot_executable


def retained_script(name, evidence):
    worker = evidence / name
    identity = evidence / (name + ".sha256")
    if not identity.exists():
        expected = snapshot_executable(Path(__file__).with_name(name), worker)
        identity.write_text(expected)
    elif digest(worker) != identity.read_text():
        raise RuntimeError("retained briefing input executable changed")
    return worker


def run_input(name, arguments, evidence, *, env=None, timeout=10):
    worker = retained_script(name, evidence)
    descriptor, path = tempfile.mkstemp(prefix="briefing-input-" if name == "briefing_x11.py" else "client-input-", suffix=".log", dir=evidence)
    os.close(descriptor)
    log = Path(path)
    try:
        run([sys.executable, worker, *arguments], timeout=timeout, log=log, env=env)
    except subprocess.CalledProcessError as error:
        raise RuntimeError(f"briefing input failed ({error.returncode}); {log}: {log.read_text(errors='replace')}") from error
    return log


def briefing_result(log):
    """The worker's JSON result line, ignoring diagnostics around it.

    The subprocess log merges stdout and stderr, so a traceback or a skip note
    can sit next to the machine-readable result. Only a line that parses as the
    result object is accepted.
    """
    for line in reversed(log.read_text(errors="replace").splitlines()):
        try:
            result = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(result, dict) and isinstance(result.get("windows"), list):
            return result
    raise RuntimeError(f"no briefing input result in {log}")


def dismiss_briefings(display, evidence, *, timeout=10):
    retained_script("namespace_x11.py", evidence)
    log = run_input("briefing_x11.py", [display], evidence, timeout=timeout)
    # A successful worker reports every window that accepted Return. An empty
    # list means the targets vanished first: nothing left to dismiss.
    result = briefing_result(log)
    windows = result["windows"]
    if any(type(window) is not int or window <= 0 for window in windows):
        raise RuntimeError(f"invalid briefing input result: {log}")
    return windows


def client_key(display, name, evidence):
    # client_x11 imports this confined-X transport, including for keyboard input.
    retained_script("namespace_x11.py", evidence)
    run_input("client_x11.py", ["key", name], evidence,
              env={**os.environ, "DISPLAY": display})


def client_xtest_click(display, x, y, evidence, button=1):
    """Click at window-relative (x, y) through the confined XTEST transport.

    HUD controls are hit-tested against window-space rects, and the client's
    XI2 mouse path ignores SendEvent, so the click is injected by the server
    with the window's root offset already applied by the worker.
    """
    retained_script("namespace_x11.py", evidence)
    run_input("client_x11.py", ["xtest-click-window", str(x), str(y), str(button)],
              evidence, env={**os.environ, "DISPLAY": display})
