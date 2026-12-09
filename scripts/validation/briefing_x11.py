#!/usr/bin/env python3
"""Disposable all-window input worker, confined to the local X namespace."""
import json
import sys
import time

from namespace_x11 import DELIVERED, DESTROYED, XErrors, deliver, open_display


def _children(root, errors):
    children = []
    failures = errors.perform(lambda: children.extend(root.query_tree().children))
    if failures:
        raise RuntimeError(f"briefing X input failed reading the window tree: {failures[0]}")
    return children


def _identify(window, errors, vanished):
    """The window's title, or None when it was destroyed while being named."""
    names = []
    try:
        failures = errors.perform(lambda: names.append(window.get_wm_name()))
    except vanished:
        # A synchronous reply request on a destroyed window raises the X error
        # directly; the global handler only sees asynchronous requests.
        return None
    if failures:
        raise RuntimeError(f"briefing X input failed naming window {window.id}: {failures[0]}")
    return names[0] or ""


def _targets(root, errors, vanished):
    """Robin windows and the ids destroyed before they could be named."""
    targets, destroyed = [], []
    for window in _children(root, errors):
        title = _identify(window, errors, vanished)
        if title is None:
            destroyed.append(window.id)
        elif "robin" in title.lower():
            targets.append(window)
    return targets, destroyed


def _exists(root, errors, target_id):
    return any(window.id == target_id for window in _children(root, errors))


def _press_return(errors, root, target, detail, X, protocol, benign):
    """The ordered requests that press Return, resumable at the failed one."""
    def focus():
        target.set_input_focus(X.RevertToPointerRoot, X.CurrentTime)
    def pause():
        time.sleep(0.15)
    steps = [focus]
    for event_type, mask in ((protocol.event.KeyPress, X.KeyPressMask),
                             (protocol.event.KeyRelease, X.KeyReleaseMask)):
        def send(event_type=event_type, mask=mask):
            target.send_event(event_type(time=X.CurrentTime, root=root, window=target,
                                         child=X.NONE, root_x=640, root_y=480,
                                         event_x=640, event_y=480, state=0,
                                         detail=detail, same_screen=1),
                              propagate=True, event_mask=mask)
        steps += [send, pause]
    return deliver(errors, steps, lambda: _exists(root, errors, target.id), benign, "briefing")


def dismiss_targets(connection, X, protocol, error_module, detail):
    """Press Return on every live Robin window and classify each target.

    Returns ``{"windows": [accepted], "refused": [alive but unaccepted],
    "destroyed": [gone before or during input]}``. A window destroyed by the
    peer exit or mission teardown is normal; finding no Robin window at all is
    the one real error.
    """
    errors = XErrors(connection)
    root = connection.screen().root
    benign = (error_module.BadWindow, error_module.BadDrawable)
    targets, destroyed = _targets(root, errors, benign)
    if not targets and not destroyed:
        raise RuntimeError("no real Robin windows for briefing dismissal")
    accepted, refused = [], []
    for target in targets:
        outcome = _press_return(errors, root, target, detail, X, protocol, benign)
        if outcome == DELIVERED:
            accepted.append(target.id)
        elif outcome == DESTROYED:
            destroyed.append(target.id)
        else:
            refused.append(target.id)
            print(f"briefing target {target.id} refused Return", file=sys.stderr, flush=True)
    return {"windows": accepted, "refused": refused, "destroyed": destroyed}


def dismiss_briefings(display):
    """Synthetic Return on every real Robin window, not merely the last one."""
    from Xlib import X, XK, protocol, error

    connection = open_display(display)
    try:
        detail = connection.keysym_to_keycode(XK.string_to_keysym("Return"))
        return dismiss_targets(connection, X, protocol, error, detail)
    finally:
        connection.close()


def main(arguments):
    print(json.dumps(dismiss_briefings(arguments[0])), flush=True)


if __name__ == "__main__":
    main(sys.argv[1:])
