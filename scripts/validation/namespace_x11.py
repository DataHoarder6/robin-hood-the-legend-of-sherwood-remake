"""Namespace-confined python-xlib transport for single-threaded diagnostics.

Linux filesystem Unix sockets are shared across network namespaces. Xvfb's
PID-based display locks can also be reused across PID namespaces. python-xlib
prefers that filesystem socket, unlike libX11's abstract-socket-first path, so
ordinary Display(':N') can inject input into another test's game.
"""

import os
import socket
import sys
from unittest.mock import patch


def _namespace_socket(name, protocol, host, number):
    if sys.platform != "linux" or protocol not in (None, "unix") or host not in ("", "unix"):
        raise RuntimeError(f"diagnostic requires a namespace-local Linux X display: {name!r}")
    connection = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        connection.connect(f"\0/tmp/.X11-unix/X{number}")
        connection.set_inheritable(False)
        return connection
    except BaseException:
        connection.close()
        raise


DELIVERED = "delivered"
DESTROYED = "destroyed"
REFUSED = "refused"


def deliver(errors, steps, exists, benign, label):
    """Deliver ordered `steps`, never repeating one that already succeeded.

    A step that fails with a benign X error (its target was destroyed mid-input)
    is retried once while `exists()` still reports the target. Steps before it
    already reached the server, so a retry resumes at the failed step instead of
    resending a KeyPress whose KeyRelease failed. Returns DELIVERED, DESTROYED
    (the target is gone) or REFUSED (it is alive but did not accept the input).
    """
    retried = set()
    index = 0
    while index < len(steps):
        failures = errors.perform(steps[index])
        fatal = [error for error in failures if not isinstance(error, benign)]
        if fatal:
            raise RuntimeError(f"{label} X input failed: {fatal[0]}")
        if [error for error in failures if isinstance(error, benign)]:
            if not exists():
                return DESTROYED
            if index in retried:
                return REFUSED
            retried.add(index)
            continue
        index += 1
    return DELIVERED


class XErrors:
    """Record asynchronous X errors instead of raising from a global handler.

    python-xlib reports request errors asynchronously, when the connection next
    syncs. A raising handler turns a benign race (a window destroyed between
    enumeration and input) into a traceback, so callers record the errors and
    classify them per target.
    """

    def __init__(self, connection):
        self.connection = connection
        self.errors = []
        connection.set_error_handler(self._record)

    def _record(self, error, _request):
        self.errors.append(error)

    def perform(self, action):
        """Run `action` (including its syncs); return errors raised meanwhile."""
        self.errors.clear()
        action()
        self.connection.sync()
        return list(self.errors)


def open_display(name=None):
    """Connect without a filesystem/TCP fallback; missing local X is an error.

    python-xlib has no public socket-injection argument. Override its transport
    factory only during construction in these single-threaded test processes;
    the established Display owns the socket afterward. Do not use this adapter
    in a multithreaded application or mutate the installed package.
    """
    from Xlib import display
    from Xlib.support import connect

    name = name if name is not None else os.environ["DISPLAY"]
    with patch.object(connect, "get_socket", _namespace_socket):
        return display.Display(name)
