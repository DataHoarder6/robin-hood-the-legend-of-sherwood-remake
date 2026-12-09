#!/usr/bin/env python3
"""Bounded synthetic input, only through the namespace-confined X transport.

Usage: client_x11.py key Escape | click X Y | move X Y | xtest-click X Y [BUTTON]
       | xtest-click-window X Y [BUTTON] | close
Keyboard/click use SendEvent; the client's XI2 mouse path needs xtest-click.
`xtest-click-window` takes coordinates relative to the Robin window, for HUD
controls whose rects the game publishes in window space.
"""
import sys
import time

from namespace_x11 import XErrors, open_display


def _children(root, errors):
    children = []
    failures = errors.perform(lambda: children.extend(root.query_tree().children))
    if failures:
        raise RuntimeError(f"client X input failed reading the window tree: {failures[0]}")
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


def _attempt(errors, action, target_id, benign, label):
    """Run `action`, retrying once while its target still exists.

    Returns False when the target disappeared (a normal peer exit), True when
    it accepted the input. Any error other than BadWindow/BadDrawable raises.
    """
    for _attempt in range(2):
        failures = errors.perform(action)
        fatal = [error for error in failures if not isinstance(error, benign)]
        if fatal:
            raise RuntimeError(f"{label} X input failed: {fatal[0]}")
        if not [error for error in failures if isinstance(error, benign)]:
            return True
        if not [window for window in _children(errors.connection.screen().root, errors)
                if window.id == target_id]:
            return False
    return False


def send_input(arguments):
    from Xlib import X, XK, protocol, error
    from Xlib.ext import xtest

    connection = open_display()
    try:
        errors = XErrors(connection)
        benign = (error.BadWindow, error.BadDrawable)
        action = arguments[0]
        root = connection.screen().root
        if action == "xtest-click":
            button = int(arguments[3]) if len(arguments) > 3 else 1
            def click():
                xtest.fake_input(connection, X.MotionNotify, x=int(arguments[1]), y=int(arguments[2]))
                connection.sync()
                xtest.fake_input(connection, X.ButtonPress, button)
                connection.sync()
                time.sleep(0.2)
                xtest.fake_input(connection, X.ButtonRelease, button)
            failures = errors.perform(click)
            if failures:
                raise RuntimeError(f"client X input failed: {failures[0]}")
            return
        targets = _targets(root, errors, benign)
        if not targets:
            raise RuntimeError("No Robin window found")
        if action == "close":
            # Preserve the existing close-first / diagnostic-input-last policy.
            target = targets[0]
            def close():
                target.send_event(protocol.event.ClientMessage(
                    window=target, client_type=connection.intern_atom("WM_PROTOCOLS"),
                    data=(32, [connection.intern_atom("WM_DELETE_WINDOW"), X.CurrentTime, 0, 0, 0])))
            _attempt(errors, close, target.id, benign, "client")
            return
        target = targets[-1]
        print(f"window={target.id} title={target.get_wm_name()}", file=sys.stderr)
        target.set_input_focus(X.RevertToPointerRoot, X.CurrentTime)
        if action == "xtest-click-window":
            # The harness has no window manager, so the top-level Robin window
            # is a direct child of root and its geometry origin is the root
            # offset the HUD's window-space rect must be shifted by.
            button = int(arguments[3]) if len(arguments) > 3 else 1
            geometry = target.get_geometry()
            x = geometry.x + int(arguments[1])
            y = geometry.y + int(arguments[2])
            xtest.fake_input(connection, X.MotionNotify, x=x, y=y)
            connection.sync()
            xtest.fake_input(connection, X.ButtonPress, button)
            connection.sync()
            time.sleep(0.2)
            xtest.fake_input(connection, X.ButtonRelease, button)
            connection.sync()
            return
        if action == "move":
            def move():
                target.set_input_focus(X.RevertToPointerRoot, X.CurrentTime)
                target.warp_pointer(int(arguments[1]), int(arguments[2]))
        elif action in ("key", "click"):
            key = action == "key"
            detail = connection.keysym_to_keycode(XK.string_to_keysym(arguments[1])) if key else 1
            px, py = (640, 480) if key else (int(arguments[1]), int(arguments[2]))
            events = ((protocol.event.KeyPress, X.KeyPressMask),
                      (protocol.event.KeyRelease, X.KeyReleaseMask)) if key else (
                      (protocol.event.ButtonPress, X.ButtonPressMask),
                      (protocol.event.ButtonRelease, X.ButtonReleaseMask))
            def press():
                target.set_input_focus(X.RevertToPointerRoot, X.CurrentTime)
                if not key:
                    target.warp_pointer(px, py)
                for index, (event_type, mask) in enumerate(events):
                    event = event_type(time=X.CurrentTime, root=root, window=target,
                                       child=X.NONE, root_x=px, root_y=py,
                                       event_x=px, event_y=py, state=0,
                                       detail=detail, same_screen=1)
                    target.send_event(event, propagate=True, event_mask=mask)
                    if index == 0:
                        errors.connection.sync()
                    time.sleep(0.15)
        else:
            raise RuntimeError(f"Unknown action: {action}")
        if action == "move":
            action_func = move
        else:
            action_func = press
        _attempt(errors, action_func, target.id, benign, "client")
    finally:
        connection.close()


if __name__ == "__main__":
    send_input(sys.argv[1:])
