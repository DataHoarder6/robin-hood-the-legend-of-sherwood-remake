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

from namespace_x11 import DESTROYED, REFUSED, XErrors, deliver, open_display


def _children(root, errors):
    children = []
    failures = errors.perform(lambda: children.extend(root.query_tree().children))
    if failures:
        raise RuntimeError(f"client X input failed reading the window tree: {failures[0]}")
    return children


def _identify(window, errors, vanished):
    """The window's title, or None when it was destroyed while being named.

    A synchronous reply request on a destroyed window raises the X error
    directly; the global handler only sees asynchronous requests.
    """
    names = []
    try:
        failures = errors.perform(lambda: names.append(window.get_wm_name()))
    except vanished:
        return None
    if failures:
        raise RuntimeError(f"client X input failed naming window {window.id}: {failures[0]}")
    return names[0] or ""


def _targets(root, errors, vanished):
    targets = []
    for window in _children(root, errors):
        title = _identify(window, errors, vanished)
        if title is not None and "robin" in title.lower():
            targets.append((window, title))
    return targets


def _exists(errors, target_id):
    return any(window.id == target_id
               for window in _children(errors.connection.screen().root, errors))


def _attempt(errors, steps, target_id, benign, label):
    """Deliver `steps`, retrying the failed one once while its target exists."""
    return deliver(errors, steps, lambda: _exists(errors, target_id), benign, label)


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
            target = targets[0][0]
            def close():
                target.send_event(protocol.event.ClientMessage(
                    window=target, client_type=connection.intern_atom("WM_PROTOCOLS"),
                    data=(32, [connection.intern_atom("WM_DELETE_WINDOW"), X.CurrentTime, 0, 0, 0])))
            outcome = _attempt(errors, [close], target.id, benign, "client")
            if outcome == REFUSED:
                raise RuntimeError(f"client window {target.id} did not accept close")
            return
        target, title = targets[-1]
        print(f"window={target.id} title={title}", file=sys.stderr)
        def focus():
            target.set_input_focus(X.RevertToPointerRoot, X.CurrentTime)
        def pause():
            time.sleep(0.15)
        steps = [focus]
        if action == "xtest-click-window":
            # The harness has no window manager, so the top-level Robin window
            # is a direct child of root and its geometry origin is the root
            # offset the HUD's window-space rect must be shifted by.
            button = int(arguments[3]) if len(arguments) > 3 else 1
            geometry = target.get_geometry()
            x = geometry.x + int(arguments[1])
            y = geometry.y + int(arguments[2])
            def motion():
                xtest.fake_input(connection, X.MotionNotify, x=x, y=y)
                connection.sync()
            def press():
                xtest.fake_input(connection, X.ButtonPress, button)
                connection.sync()
            def release():
                xtest.fake_input(connection, X.ButtonRelease, button)
                connection.sync()
            steps += [motion, press, pause, release]
        elif action == "move":
            def warp():
                target.warp_pointer(int(arguments[1]), int(arguments[2]))
            steps += [warp]
        elif action in ("key", "click"):
            key = action == "key"
            detail = connection.keysym_to_keycode(XK.string_to_keysym(arguments[1])) if key else 1
            px, py = (640, 480) if key else (int(arguments[1]), int(arguments[2]))
            events = ((protocol.event.KeyPress, X.KeyPressMask),
                      (protocol.event.KeyRelease, X.KeyReleaseMask)) if key else (
                      (protocol.event.ButtonPress, X.ButtonPressMask),
                      (protocol.event.ButtonRelease, X.ButtonReleaseMask))
            if not key:
                def warp():
                    target.warp_pointer(px, py)
                steps.append(warp)
            for event_type, mask in events:
                def send(event_type=event_type, mask=mask):
                    target.send_event(event_type(time=X.CurrentTime, root=root, window=target,
                                                 child=X.NONE, root_x=px, root_y=py,
                                                 event_x=px, event_y=py, state=0,
                                                 detail=detail, same_screen=1),
                                      propagate=True, event_mask=mask)
                steps += [send, pause]
        else:
            raise RuntimeError(f"Unknown action: {action}")
        outcome = _attempt(errors, steps, target.id, benign, "client")
        if outcome == DESTROYED:
            raise RuntimeError(f"client window {target.id} vanished before accepting {action}")
        if outcome == REFUSED:
            raise RuntimeError(f"client window {target.id} did not accept {action}")
    finally:
        connection.close()


if __name__ == "__main__":
    send_input(sys.argv[1:])
