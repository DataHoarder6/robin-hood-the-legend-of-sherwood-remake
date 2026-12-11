"""Failure-path evidence tests; no game data, graphics stack or Rust build."""
import contextlib
import io
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import Mock, patch

import briefing_x11
import client_x11
import frame_steps_live as frame
import input_worker
import namespace_x11
import runtime_evidence as evidence


class FakeBadWindow(Exception):
    pass


class FakeBadDrawable(Exception):
    pass


class FakeOtherError(Exception):
    pass


class FakeEvent:
    def __init__(self, **fields):
        self.fields = fields


class FakeWindow:
    def __init__(self, identifier, root, name="Robin"):
        self.id = identifier
        self.root = root
        self.name = name
        self.alive = True
        self.attempts = 0
        self.fail_focus = False

    def get_wm_name(self):
        return self.name

    def set_input_focus(self, *_arguments):
        self.attempts += 1
        if not self.alive or self.fail_focus:
            self.root.connection.pending.append(FakeBadWindow(self.id))

    def send_event(self, _event, **_keywords):
        if not self.alive:
            self.root.connection.pending.append(FakeBadWindow(self.id))


class FakeRoot:
    def __init__(self, connection, windows):
        self.connection = connection
        self.windows = windows

    def query_tree(self):
        return SimpleNamespace(children=[window for window in self.windows if window.alive])


class FakeConnection:
    def __init__(self, windows):
        self.pending = []
        self.handler = None
        self.root = FakeRoot(self, windows)

    def set_error_handler(self, handler):
        self.handler = handler

    def sync(self):
        while self.pending:
            self.handler(self.pending.pop(0), None)

    def screen(self):
        return SimpleNamespace(root=self.root)

    def keysym_to_keycode(self, _keysym):
        return 36

    def intern_atom(self, _name):
        return 1

    def close(self):
        pass


def fake_x():
    return (SimpleNamespace(RevertToPointerRoot=1, CurrentTime=0, NONE=0,
                            KeyPressMask=1, KeyReleaseMask=2),
            SimpleNamespace(event=SimpleNamespace(KeyPress=FakeEvent,
                                                  KeyRelease=FakeEvent)),
            SimpleNamespace(BadWindow=FakeBadWindow, BadDrawable=FakeBadDrawable))


class RuntimeEvidenceTests(unittest.TestCase):
    def test_client_key_and_click_use_confined_adapter_and_last_robin_window(self):
        for arguments in (["key", "F5"], ["click", "100", "200"]):
            with self.subTest(arguments=arguments):
                windows = [Mock(id=11), Mock(id=33)]
                for window in windows:
                    window.get_wm_name.return_value = "Robin"
                connection = Mock()
                connection.screen.return_value.root.query_tree.return_value.children = windows
                xlib = SimpleNamespace(X=SimpleNamespace(RevertToPointerRoot=1, CurrentTime=0,
                    NONE=0, KeyPressMask=1, KeyReleaseMask=2, ButtonPressMask=4, ButtonReleaseMask=8),
                    XK=Mock(), protocol=Mock(),
                    error=SimpleNamespace(BadWindow=FakeBadWindow, BadDrawable=FakeBadDrawable))
                with patch.dict(sys.modules, {"Xlib": xlib, "Xlib.ext": SimpleNamespace(xtest=Mock())}), \
                     patch.object(client_x11, "open_display", return_value=connection) as opened, \
                     patch.object(client_x11.time, "sleep"), contextlib.redirect_stdout(io.StringIO()), \
                     contextlib.redirect_stderr(io.StringIO()):
                    client_x11.send_input(arguments)
                opened.assert_called_once_with()
                windows[0].send_event.assert_not_called()
                self.assertEqual(windows[1].send_event.call_count, 2)
                connection.close.assert_called_once()

    def test_briefing_targets_every_robin_window_through_confined_adapter(self):
        windows = [Mock(id=11), Mock(id=22), Mock(id=33)]
        for window, title in zip(windows, ("Robin host", "not the game", "Robin peer")):
            window.get_wm_name.return_value = title
        connection = Mock()
        connection.screen.return_value.root.query_tree.return_value.children = windows
        xlib = SimpleNamespace(X=SimpleNamespace(RevertToPointerRoot=1, CurrentTime=0,
            NONE=0, KeyPressMask=1, KeyReleaseMask=2), XK=Mock(), protocol=Mock(),
            error=SimpleNamespace(BadWindow=FakeBadWindow, BadDrawable=FakeBadDrawable))
        with patch.dict(sys.modules, {"Xlib": xlib}), \
             patch.object(briefing_x11, "open_display", return_value=connection) as opened, \
             patch.object(briefing_x11.time, "sleep"):
            self.assertEqual(briefing_x11.dismiss_briefings(":77"),
                             {"windows": [11, 33], "refused": [], "destroyed": []})
        opened.assert_called_once_with(":77")
        self.assertEqual(windows[0].send_event.call_count, 2)
        windows[1].send_event.assert_not_called()
        self.assertEqual(windows[2].send_event.call_count, 2)
        connection.close.assert_called_once()

    def test_briefing_skips_a_window_destroyed_before_its_input(self):
        connection = FakeConnection([])
        alive, doomed = FakeWindow(11, connection.root), FakeWindow(22, connection.root)
        connection.root.windows[:] = [alive, doomed]
        original = doomed.set_input_focus
        def destroy_then_focus(*arguments):
            original(*arguments)
            doomed.alive = False
        doomed.set_input_focus = destroy_then_focus
        X, protocol, error = fake_x()
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(briefing_x11.dismiss_targets(connection, X, protocol, error, 36),
                             {"windows": [11], "refused": [], "destroyed": [22]})
        self.assertEqual(doomed.attempts, 1)

    def test_briefing_skips_a_window_destroyed_while_enumerating(self):
        connection = FakeConnection([])
        alive, doomed = FakeWindow(11, connection.root), FakeWindow(22, connection.root)
        connection.root.windows[:] = [alive, doomed]
        def gone():
            raise FakeBadWindow(22)
        doomed.get_wm_name = gone
        X, protocol, error = fake_x()
        self.assertEqual(briefing_x11.dismiss_targets(connection, X, protocol, error, 36),
                         {"windows": [11], "refused": [], "destroyed": [22]})

    def test_briefing_retries_once_while_the_window_still_exists(self):
        connection = FakeConnection([])
        stubborn = FakeWindow(33, connection.root)
        stubborn.fail_focus = True
        connection.root.windows[:] = [stubborn]
        X, protocol, error = fake_x()
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(briefing_x11.dismiss_targets(connection, X, protocol, error, 36),
                             {"windows": [], "refused": [33], "destroyed": []})
        self.assertEqual(stubborn.attempts, 2)

    def test_briefing_raises_on_an_unexpected_x_error(self):
        connection = FakeConnection([])
        window = FakeWindow(44, connection.root)
        connection.root.windows[:] = [window]
        def fail(*_arguments):
            connection.pending.append(FakeOtherError("protocol"))
        window.set_input_focus = fail
        X, protocol, error = fake_x()
        with self.assertRaisesRegex(RuntimeError, "protocol"):
            briefing_x11.dismiss_targets(connection, X, protocol, error, 36)

    def test_briefing_with_no_robin_window_is_the_one_real_error(self):
        connection = FakeConnection([])
        X, protocol, error = fake_x()
        with self.assertRaisesRegex(RuntimeError, "no real Robin windows"):
            briefing_x11.dismiss_targets(connection, X, protocol, error, 36)

    def test_briefing_stdout_carries_only_the_machine_result(self):
        connection = FakeConnection([])
        alive, doomed, stubborn = (FakeWindow(11, connection.root),
                                   FakeWindow(22, connection.root),
                                   FakeWindow(33, connection.root))
        connection.root.windows[:] = [alive, doomed, stubborn]
        original = doomed.set_input_focus
        def destroy_then_focus(*arguments):
            original(*arguments)
            doomed.alive = False
        doomed.set_input_focus = destroy_then_focus
        stubborn.fail_focus = True
        X, protocol, error = fake_x()
        xlib = SimpleNamespace(X=X, XK=Mock(), protocol=protocol, error=error)
        out, err = io.StringIO(), io.StringIO()
        with patch.dict(sys.modules, {"Xlib": xlib}), \
             patch.object(briefing_x11, "open_display", return_value=connection), \
             patch.object(briefing_x11.time, "sleep"), \
             contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            briefing_x11.main([":77"])
        self.assertEqual(json.loads(out.getvalue()),
                         {"windows": [11], "refused": [33], "destroyed": [22]})
        self.assertEqual(len(out.getvalue().splitlines()), 1)
        self.assertIn("briefing target 33 refused Return", err.getvalue())

    def test_client_reports_a_window_destroyed_before_its_input(self):
        connection = FakeConnection([])
        doomed = FakeWindow(22, connection.root)
        connection.root.windows[:] = [doomed]
        original = doomed.set_input_focus
        def destroy_then_focus(*arguments):
            original(*arguments)
            doomed.alive = False
        doomed.set_input_focus = destroy_then_focus
        xlib = SimpleNamespace(X=SimpleNamespace(RevertToPointerRoot=1, CurrentTime=0,
            NONE=0, KeyPressMask=1, KeyReleaseMask=2),
            XK=Mock(), protocol=Mock(),
            error=SimpleNamespace(BadWindow=FakeBadWindow, BadDrawable=FakeBadDrawable))
        with patch.dict(sys.modules, {"Xlib": xlib, "Xlib.ext": SimpleNamespace(xtest=Mock())}), \
             patch.object(client_x11, "open_display", return_value=connection), \
             patch.object(client_x11.time, "sleep"), \
             patch.object(connection, "close", wraps=connection.close) as closed, \
             contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaisesRegex(RuntimeError, "vanished before accepting key"):
                client_x11.send_input(["key", "Escape"])
        self.assertEqual(doomed.attempts, 1)
        closed.assert_called_once()

    def test_client_close_accepts_an_already_destroyed_window(self):
        connection = FakeConnection([])
        doomed = FakeWindow(22, connection.root)
        connection.root.windows[:] = [doomed]
        def destroy(_event, **_keywords):
            doomed.alive = False
            connection.pending.append(FakeBadWindow(22))
        doomed.send_event = destroy
        xlib = SimpleNamespace(X=SimpleNamespace(RevertToPointerRoot=1, CurrentTime=0,
            NONE=0, KeyPressMask=1, KeyReleaseMask=2),
            XK=Mock(), protocol=Mock(),
            error=SimpleNamespace(BadWindow=FakeBadWindow, BadDrawable=FakeBadDrawable))
        with patch.dict(sys.modules, {"Xlib": xlib, "Xlib.ext": SimpleNamespace(xtest=Mock())}), \
             patch.object(client_x11, "open_display", return_value=connection), \
             contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            client_x11.send_input(["close"])


    @unittest.skipUnless(sys.platform == "linux", "Linux abstract sockets")
    def test_confined_transport_connects_real_abstract_socket_only(self):
        with tempfile.TemporaryDirectory() as temporary:
            number = Path(temporary).name + "-diagnostic"
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as server:
                server.bind("\0/tmp/.X11-unix/X" + number)
                server.listen(1)
                connection = namespace_x11._namespace_socket(":" + number, None, "", number)
                accepted, _ = server.accept()
                with connection, accepted:
                    connection.sendall(b"confined")
                    self.assertEqual(accepted.recv(8), b"confined")
            with self.assertRaises(OSError):
                namespace_x11._namespace_socket(":" + number, None, "", number)

    def test_retained_client_does_not_follow_rebuilt_input(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            source = root / "robin"
            source.write_bytes(b"build one")
            retained = root / "evidence"
            retained.mkdir()
            summary = {}
            binary = evidence.snapshot_client(source, retained, summary)
            source.write_bytes(b"build two")
            evidence.verify_client(binary, summary)
            self.assertEqual(binary.read_bytes(), b"build one")
            binary.chmod(0o755)
            binary.write_bytes(b"corrupt retained output")
            with self.assertRaisesRegex(RuntimeError, "changed before launch"):
                evidence.verify_client(binary, summary)

    def test_input_subprocess_keeps_all_window_ids_and_detects_changed_worker(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            def successful(argv, **kwargs):
                # stderr diagnostics share the log with the machine result.
                kwargs["log"].write_text(
                    "briefing target 99 refused Return\n"
                    '{"windows": [101, 202], "refused": [99], "destroyed": []}\n')
            with patch.object(input_worker, "run", successful):
                self.assertEqual(input_worker.dismiss_briefings(":1", root),
                                 {"windows": [101, 202], "refused": [99], "destroyed": []})
                worker = root / "briefing_x11.py"
                worker.chmod(0o755)
                worker.write_text("changed input")
                with self.assertRaisesRegex(RuntimeError, "input executable changed"):
                    input_worker.dismiss_briefings(":1", root)

    def test_input_result_accepts_an_empty_window_list_as_nothing_to_dismiss(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            def successful(argv, **kwargs):
                kwargs["log"].write_text('{"windows": [], "refused": [], "destroyed": [99]}\n')
            with patch.object(input_worker, "run", successful):
                self.assertEqual(input_worker.dismiss_briefings(":1", root),
                                 {"windows": [], "refused": [], "destroyed": [99]})

    def test_input_result_ignores_a_traceback_without_a_result_line(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            def failed(argv, **kwargs):
                kwargs["log"].write_text(
                    "Traceback (most recent call last):\n"
                    '  File "briefing_x11.py", line 1, in <module>\n'
                    "RuntimeError: briefing X input failed: BadWindow\n")
            with patch.object(input_worker, "run", failed):
                with self.assertRaisesRegex(RuntimeError, "no briefing input result"):
                    input_worker.dismiss_briefings(":1", root)

    def test_fatal_native_input_exit_is_confined_and_log_retained(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            def snapshot(_source, target):
                target.write_text("import os,sys\nprint('BadWindow: window disappeared', file=sys.stderr, flush=True)\nos._exit(17)\n")
                return evidence.digest(target)
            with patch.object(input_worker, "snapshot_executable", snapshot), contextlib.redirect_stdout(io.StringIO()):
                with self.assertRaisesRegex(RuntimeError, "BadWindow"):
                    input_worker.dismiss_briefings(":1", root)
            self.assertIn("BadWindow", next(root.glob("briefing-input-*.log")).read_text())

    def test_input_timeout_reaps_worker_and_retains_log(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            pidfile = root / "worker.pid"
            def snapshot(_source, target):
                target.write_text(f"import os,pathlib,time\npathlib.Path({str(pidfile)!r}).write_text(str(os.getpid()))\ntime.sleep(60)\n")
                return evidence.digest(target)
            with patch.object(input_worker, "snapshot_executable", snapshot), contextlib.redirect_stdout(io.StringIO()):
                # The worker must start and write its pid before the timeout:
                # 0.3 s was shorter than a Python start under a loaded host.
                # H40: a timeout is a failed dismissal (RuntimeError the
                # driver retries within budget), never TimeoutExpired
                # escaping `keep_moving`/`poll` and killing the row.
                with self.assertRaisesRegex(RuntimeError, "timed out"):
                    input_worker.dismiss_briefings(":1", root, timeout=2.0)
            with self.assertRaises(ProcessLookupError):
                os.kill(int(pidfile.read_text()), 0)
            self.assertTrue(list(root.glob("briefing-input-*.log")))

    def test_driver_failure_paths_write_reports_and_reap_children(self):
        cases = [RuntimeError("BadWindow: window disappeared"),
                 RuntimeError("no real Robin windows for briefing dismissal"),
                 RuntimeError("live game exited 7 during injection"),
                 subprocess.TimeoutExpired("input", 10),
                 evidence.DriverInterrupted("bounded driver interrupted by signal 15")]
        for error in cases:
            with self.subTest(error=str(error)), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                source = root / "robin"
                source.write_bytes(b"fake game, never executed")
                output = root / "evidence"
                children = []
                original_popen = subprocess.Popen
                def launch(argv, **kwargs):
                    if argv[0] == "Xvfb":
                        descriptor = kwargs["pass_fds"][0]
                        code = f"import os,time; os.write({descriptor}, b'77\\n'); os.close({descriptor}); time.sleep(60)"
                    else:
                        code = "import time; time.sleep(60)"
                    child = original_popen([sys.executable, "-c", code], **kwargs)
                    children.append(child)
                    return child
                argv = ["frame_steps_live", "--binary", str(source), "--data", str(root),
                        "--evidence", str(output), "--snapshot", "fixture"]
                # One poll: missing windows is retriable at startup, then the
                # ordinary bounded wait must fail with retained evidence.
                with patch.object(sys, "argv", argv), \
                     patch.object(frame, "require_python_xlib"), \
                     patch.object(frame.subprocess, "Popen", launch), \
                     patch.object(frame.subprocess, "check_output", return_value=b'[{"ifname":"lo"}]'), \
                     patch.object(frame.subprocess, "run"), \
                     patch.object(frame, "dismiss_briefings", side_effect=error), \
                     patch.object(frame.urllib.request, "urlopen", side_effect=OSError("no game RPC")), \
                     patch.object(frame.time, "monotonic", side_effect=[0, 0, 91]), \
                     patch.object(frame.time, "sleep"), \
                     patch.object(frame.signal, "signal"), \
                     patch.object(frame.signal, "alarm"), \
                     contextlib.redirect_stdout(io.StringIO()):
                    self.assertEqual(frame.main(), 1)
                result = json.loads((output / "summary.json").read_text())
                self.assertFalse(result["completed"])
                self.assertIn("error", result)
                self.assertTrue(result["binary_sha256"])
                self.assertEqual(len(children), 2)
                for child in children:
                    self.assertIsNotNone(child.poll())
                    with self.assertRaises(ProcessLookupError):
                        os.kill(child.pid, 0)

    def test_missing_binary_still_writes_structured_summary(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            argv = ["frame_steps_live", "--binary", str(root / "missing"), "--data", str(root),
                    "--evidence", str(root / "evidence"), "--snapshot", "fixture"]
            with patch.object(sys, "argv", argv), patch.object(frame.signal, "signal"), \
                 patch.object(frame.signal, "alarm"), contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(frame.main(), 1)
            report = json.loads((root / "evidence/summary.json").read_text())
            self.assertEqual(report["error_type"], "FileNotFoundError")
            self.assertFalse(report["completed"])


if __name__ == "__main__":
    unittest.main()
