#!/usr/bin/env python3
"""Disposable all-window input worker, confined to the local X namespace."""
import json
import sys
import time

from namespace_x11 import XErrors, open_display


def _children(root, errors):
    children = []
    failures = errors.perform(lambda: children.extend(root.query_tree().children))
    if failures:
        raise RuntimeError(f"briefing X input failed reading the window tree: {failures[0]}")
    return children


def _robin(window, errors, vanished):
    names = []
    try:
        failures = errors.perform(lambda: names.append(window.get_wm_name()))
    except vanished:
        # A synchronous reply request on a destroyed window raises the X error
        # directly; the global handler only sees asynchronous requests.
        return False
    if failures:
        return False
    return "robin" in (names[0] or "").lower()


def _targets(root, errors, vanished):
    return [window for window in _children(root, errors)
            if _robin(window, errors, vanished)]


def _press_return(errors, root, target, detail, X, protocol):
    def action():
        target.set_input_focus(X.RevertToPointerRoot, X.CurrentTime)
        for index, (event_type, mask) in enumerate(
                ((protocol.event.KeyPress, X.KeyPressMask),
                 (protocol.event.KeyRelease, X.KeyReleaseMask))):
            event = event_type(time=X.CurrentTime, root=root, window=target,
                               child=X.NONE, root_x=640, root_y=480,
                               event_x=640, event_y=480, state=0,
                               detail=detail, same_screen=1)
            target.send_event(event, propagate=True, event_mask=mask)
            if index == 0:
                errors.connection.sync()
            time.sleep(0.15)
    return errors.perform(action)


def _dismiss_target(errors, root, target, detail, X, protocol, benign):
    """Return whether `target` accepted Return; retry once while it exists."""
    for _attempt in range(2):
        failures = _press_return(errors, root, target, detail, X, protocol)
        fatal = [error for error in failures if not isinstance(error, benign)]
        if fatal:
            raise RuntimeError(f"briefing X input failed: {fatal[0]}")
        if not [error for error in failures if isinstance(error, benign)]:
            return True
        if target.id not in {window.id for window in _children(root, errors)}:
            return False
    return False


def dismiss_targets(connection, X, protocol, error_module, detail):
    """Press Return on every live Robin window; return the ids that accepted.

    A window destroyed after enumeration is skipped, not raised: the peer exit
    or mission teardown that destroys it is normal. Finding no Robin window at
    all is the one real error.
    """
    errors = XErrors(connection)
    root = connection.screen().root
    benign = (error_module.BadWindow, error_module.BadDrawable)
    targets = _targets(root, errors, benign)
    if not targets:
        raise RuntimeError("no real Robin windows for briefing dismissal")
    accepted, skipped = [], []
    for target in targets:
        if _dismiss_target(errors, root, target, detail, X, protocol, benign):
            accepted.append(target.id)
        else:
            skipped.append(target.id)
            print(f"briefing target {target.id} did not accept Return; skipped",
                  file=sys.stderr, flush=True)
    return {"windows": accepted, "skipped": skipped}


def dismiss_briefings(display):
    """Synthetic Return on every real Robin window, not merely the last one."""
    from Xlib import X, XK, protocol, error

    connection = open_display(display)
    try:
        detail = connection.keysym_to_keycode(XK.string_to_keysym("Return"))
        return dismiss_targets(connection, X, protocol, error, detail)
    finally:
        connection.close()


if __name__ == "__main__":
    print(json.dumps(dismiss_briefings(sys.argv[1])), flush=True)
