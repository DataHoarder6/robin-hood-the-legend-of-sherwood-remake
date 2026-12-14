#!/usr/bin/env python3
"""Bounded, loopback-isolated production-process multiplayer diagnostic.

Tier-2 soak: N production processes (host + N-1 clients, ports
7780..7780+N-1) driven over their HTTP command surfaces.  The default
``--players 2`` preserves the original two-process diagnostic exactly
(same argv, ports, isolation dirs, command order, and freeze/reconnect
sequence); ``--players 3..5`` generalizes it, and ``--soak-seconds``
adds a round-robin all-seats driving phase.

Build separately. Run with `unshare --user --map-root-user --net python3 ...`.
The driver refuses a network namespace with any non-loopback interface.
It never edits game data or reuses a player's save/identity directory.
"""

import argparse
import concurrent.futures
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import time
import traceback
import urllib.request


from input_worker import dismiss_briefings
from lifecycle_gate import require_python_xlib
from runtime_evidence import DriverInterrupted, failure, finish_children, snapshot_client, stop_process_group, verify_client


ANSI = re.compile(r"\x1b\[[0-9;]*m")

BASE_PORT = 7780


def peer_name(seat):
    """Deterministic process nickname/isolation-dir/log stem per seat."""
    if seat == 0:
        return "host"
    if seat == 1:
        return "peer"
    return f"peer{seat}"


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--data", type=Path, required=True)
    parser.add_argument("--evidence", type=Path, required=True)
    parser.add_argument("--headless", action="store_true")
    parser.add_argument("--mission")
    parser.add_argument("--snapshot", required=True,
                        help="source revision used to build the supplied executable")
    parser.add_argument("--players", type=int, default=2,
                        help="production processes/seats, 2..5 (default 2 preserves the original diagnostic)")
    parser.add_argument("--soak-seconds", type=int, default=0,
                        help="after the same-process reconnect, drive round-robin commands from all "
                             "seats for this many wall seconds (0 = original short diagnostic)")
    parser.add_argument("--observe-hashes-before-reconnect", action="store_true",
                        help="require a post-bootstrap hash comparison before attempting resynchronization")
    parser.add_argument("--restart-process", action="store_true",
                        help="also diagnose process restart. 2 players: same-install relaunch reclaims "
                             "the seat (original behavior). >2 players: a fresh-identity relaunch is a "
                             "new transport owner; host survival and survivor hash reconciliation are "
                             "asserted instead of seat preservation")
    args = parser.parse_args()
    if not 2 <= args.players <= 5:
        parser.error("--players takes a count in 2..5")
    if args.soak_seconds < 0:
        parser.error("--soak-seconds must be >= 0")
    ports = [BASE_PORT + seat for seat in range(args.players)]
    evidence = args.evidence.resolve()
    evidence.mkdir(parents=True, exist_ok=False)
    transcript = (evidence / "events.jsonl").open("w", buffering=1)
    children, opened = [], [transcript]
    summary = {"snapshot": args.snapshot, "binary_source": str(args.binary), "data": str(args.data),
               "headless": args.headless, "players": args.players, "ports": ports,
               "checks": {}, "completed": False}
    (evidence / "summary.json").write_text(json.dumps(summary, indent=2))
    started = time.monotonic()

    def event(kind, **fields):
        record = {"elapsed_s": round(time.monotonic() - started, 3), "event": kind, **fields}
        transcript.write(json.dumps(record) + "\n")
        print(json.dumps(record), flush=True)

    def wait_for(description, predicate, seconds=60):
        deadline = time.monotonic() + seconds
        latest = None
        while time.monotonic() < deadline:
            try:
                result = predicate()
                if result:
                    event("observed", description=description)
                    return result
            except (OSError, ValueError, TimeoutError) as error:
                latest = str(error)
            # Full-game missions announce story modals (e.g. PopupText)
            # asynchronously after the one-shot briefing dismissal below;
            # the sim pauses until a seat dismisses them, so advancing
            # waits must answer new announcements (see the page warden
            # in docs/slop/browser-seat.md section 10.4).
            dismiss_new_modals()
            time.sleep(0.1)
        raise RuntimeError(f"timed out: {description}; last transient error={latest}")

    def request(port, path, body=None, timeout=5):
        payload = None if body is None else json.dumps(body).encode()
        req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", data=payload,
                                     headers={"Content-Type": "application/json"})
        with urllib.request.urlopen(req, timeout=timeout) as response:
            return json.load(response)

    def seats(dump):
        if isinstance(dump, dict):
            candidate = dump.get("seats")
            if isinstance(candidate, list) and candidate and "is_lock_alt" in candidate[0]:
                return candidate
            for value in dump.values():
                found = seats(value)
                if found is not None:
                    return found
        elif isinstance(dump, list):
            for value in dump:
                found = seats(value)
                if found is not None:
                    return found
        return None

    def dump_state(label, port):
        result = request(port, "/engine-dump", timeout=15)
        (evidence / f"{label}.engine.json").write_text(json.dumps(result))
        view = seats(result)
        if view is None:
            raise RuntimeError("engine dump omitted deterministic seats")
        event("engine_snapshot", label=label, state=request(port, "/state"), seats=view)
        return view

    def command(port, value):
        result = request(port, "/command", value)
        event("command", port=port, command=value, response=result)
        if "error" in result:
            raise RuntimeError(f"command rejected: {result}")
        return result

    display = None
    modal_log_paths = []
    modal_watch = {"checked_at": 0.0, "announced_at_press": -1, "presses": 0, "last_press_at": 0.0}
    def interrupted(signum, _frame):
        raise DriverInterrupted(f"bounded driver interrupted by signal {signum}")
    signal.signal(signal.SIGINT, interrupted)
    signal.signal(signal.SIGTERM, interrupted)
    signal.signal(signal.SIGALRM, interrupted)
    signal.alarm(540)
    try:
        binary = snapshot_client(args.binary.resolve(strict=True), evidence, summary)
        data = args.data.resolve(strict=True)
        if not args.headless:
            require_python_xlib()
        (evidence / "driver.py").write_bytes(Path(__file__).read_bytes())
        interfaces = json.loads(subprocess.check_output(["ip", "-j", "link", "show"], timeout=10))
        if sorted(interface["ifname"] for interface in interfaces) != ["lo"]:
            raise RuntimeError("refusing non-isolated network namespace")
        subprocess.run(["ip", "link", "set", "lo", "up"], check=True, timeout=10)
        summary["network_interfaces"] = ["lo"]
        if not args.headless:
            read_fd, write_fd = os.pipe()
            logfile = (evidence / "xvfb.log").open("w")
            opened.append(logfile)
            xvfb = subprocess.Popen(["Xvfb", "-displayfd", str(write_fd), "-screen", "0",
                                     "1280x1024x24", "-nolisten", "tcp", "-ac"],
                                    start_new_session=True, pass_fds=(write_fd,), stdout=logfile, stderr=subprocess.STDOUT)
            children.append(xvfb)
            os.close(write_fd)
            with os.fdopen(read_fd) as handle:
                display = ":" + handle.readline().strip()
            event("display", display=display)

        def launch(name, port, connect=None, restart=False, root_name=None):
            peer_root = evidence / (root_name if root_name is not None
                                    else ("host" if connect is None else "peer"))
            peer_root.mkdir(exist_ok=True)
            for directory in ("save", "config", "cache", "data", "runtime", "cwd"):
                (peer_root / directory).mkdir(exist_ok=True, mode=0o700)
            shutil.copytree(Path(__file__).resolve().parents[2] / "assets/core-datadir",
                            peer_root / "cwd/assets/core-datadir", dirs_exist_ok=True)
            env = os.environ.copy()
            for key in ("ROBINHOOD_OVERLAY_DATA_DIRS", "ROBIN_WAIT_FOR_COMMAND", "WAYLAND_DISPLAY"):
                env.pop(key, None)
            env.update(ROBINHOOD_DATA_DIR=str(data), ROBINHOOD_SAVE_DIR=str(peer_root / "save"),
                       XDG_CONFIG_HOME=str(peer_root / "config"), XDG_CACHE_HOME=str(peer_root / "cache"),
                       XDG_DATA_HOME=str(peer_root / "data"), XDG_RUNTIME_DIR=str(peer_root / "runtime"),
                       RUST_LOG="info,robin_rs::game_session=debug,robin_rs::multiplayer=debug",
                       WGPU_BACKEND="vulkan")
            if display:
                env["DISPLAY"] = display
            argv = [str(binary), "--no-sound", "--mp-nickname", name,
                    "--http-server", str(port), "--mp-browser-join-links", "false"]
            if args.headless:
                argv.append("--headless")
            if args.mission:
                argv += ["--mission", args.mission]
            if connect is None:
                argv += ["--server", "--mp-expected-players", str(args.players), "--record",
                         str(evidence / "host.rhrec.jsonl")]
            else:
                argv += ["--connect", json.dumps(connect)]
            if restart:
                logpath = evidence / ("peer-restarted.log" if name == "renamed-peer" else f"{name}.log")
            else:
                logpath = evidence / f"{name}.log"
            logfile = logpath.open("w")
            opened.append(logfile)
            modal_log_paths.append(logpath)
            verify_client(binary, summary)
            process = subprocess.Popen(argv, start_new_session=True, cwd=peer_root / "cwd", env=env,
                                       stdout=logfile, stderr=subprocess.STDOUT)
            children.append(process)
            event("launch", peer=name, pid=process.pid, argv=argv, log=str(logpath))
            return process, logpath

        def log(path):
            return ANSI.sub("", path.read_text(errors="replace"))

        def host_modal_counts():
            # The host is launched first, so its log is modal_log_paths[0];
            # one announced/acked pair per story modal on the authority.
            if not modal_log_paths or not modal_log_paths[0].exists():
                return 0, 0
            text = log(modal_log_paths[0])
            return text.count("kind=modal_announced"), text.count("kind=modal_acked")

        def dismiss_new_modals():
            # Answer outstanding story modals with the same synthetic
            # Return the briefing dismissal uses. A modal announced
            # before the one-shot briefing press can race it (the press
            # lands before the page is presented), so press while the
            # host still has announced-but-unacked modals: at most two
            # presses per announcement count, the retry at least 5s
            # after the first, and only while a modal is outstanding.
            # Throttled so polling waits do not re-read the log per tick,
            # and a no-op without a display (headless drivers dismiss
            # modals in-process).
            if not display:
                return
            now = time.monotonic()
            if now - modal_watch["checked_at"] < 1.0:
                return
            modal_watch["checked_at"] = now
            announced, acked = host_modal_counts()
            if announced <= acked:
                modal_watch.update(announced_at_press=announced, presses=0)
                return
            if announced != modal_watch["announced_at_press"]:
                modal_watch.update(announced_at_press=announced, presses=0)
            if modal_watch["presses"] >= 2:
                return
            if modal_watch["presses"] >= 1 and now - modal_watch["last_press_at"] < 5.0:
                return
            modal_watch.update(presses=modal_watch["presses"] + 1, last_press_at=now)
            try:
                windows = dismiss_briefings(display, evidence)
            except RuntimeError as error:
                if "no real Robin windows" not in str(error):
                    raise
                event("modal_dismiss_no_windows", announced=announced, acked=acked,
                      error=str(error))
                return
            event("modal_dismiss_return", windows=windows, announced=announced, acked=acked)

        def hash_frames(text):
            return [int(frame) for frame in re.findall(r"multiplayer hash OK frame=(\d+)", text)]

        def begun(text):
            # The apply-path peers log the literal barrier line; the
            # frame-aware drain path logs the admission transition into
            # waiting_for_start (then running) instead. Either is the
            # same BeginSim evidence.
            return ("begin-sim barrier released" in text or "waiting_for_start" in text
                    or "→ running" in text)

        host, host_log = launch("host", ports[0])

        def endpoint_id():
            match = re.search(r"hosting on iroh endpoint ([0-9a-f]{64})", log(host_log))
            if host.poll() is not None:
                raise RuntimeError(f"host exited {host.returncode}; inspect {host_log}")
            return match.group(1) if match else None

        host_id = wait_for("host endpoint bound", endpoint_id, 120)
        inodes = set()
        for descriptor in Path(f"/proc/{host.pid}/fd").iterdir():
            try:
                match = re.fullmatch(r"socket:\[(\d+)\]", os.readlink(descriptor))
                if match:
                    inodes.add(match.group(1))
            except FileNotFoundError:
                pass
        ports_owned = set()
        for line in Path(f"/proc/{host.pid}/net/udp").read_text().splitlines()[1:]:
            fields = line.split()
            if fields[9] in inodes:
                ports_owned.add(int(fields[1].split(":")[1], 16))
        if not ports_owned:
            raise RuntimeError("host has no owned IPv4 UDP socket")
        connect = {"id": host_id, "addrs": [{"Ip": f"127.0.0.1:{port}"} for port in sorted(ports_owned)]}
        (evidence / "connect.json").write_text(json.dumps(connect, indent=2))

        # Clients in seat order: seat 1 is the original "peer", seats 2+
        # are "peer2", "peer3", ... on successive HTTP ports.
        clients = []
        for seat in range(1, args.players):
            name = peer_name(seat)
            process, logpath = launch(name, ports[seat], connect, root_name=name)
            clients.append({"seat": seat, "name": name, "port": ports[seat],
                            "process": process, "log": logpath})
            if seat < args.players - 1:
                # Stagger admissions beyond the first client: let this
                # peer reach ready-to-sim (snapshot adopted, seat
                # announced to the host) before spawning the next, so
                # each joiner adopts a host snapshot that already
                # carries the earlier seats. The 2-player path has no
                # next client and is unchanged.
                wait_for(f"{name} ready-to-sim",
                         lambda path=logpath: "ready-to-sim announced" in log(path), 120)
                if process.poll() is not None:
                    raise RuntimeError(f"{name} exited during staggered admission")
        peer, peer_log = clients[0]["process"], clients[0]["log"]
        for name, process, path in ([("host", host, host_log)]
                                    + [(c["name"], c["process"], c["log"]) for c in clients]):
            wait_for(f"{name} BeginSim", lambda path=path: begun(log(path)), 120)
            if process.poll() is not None:
                raise RuntimeError(f"{name} exited during admission")
        summary["checks"]["two_production_processes_admitted"] = True
        summary["checks"]["all_production_processes_admitted"] = True
        if display:
            event("synthetic_briefing_return", windows=dismiss_briefings(display, evidence))
        # BeginSim advertises a future wall-clock release; ConnectSeat is a
        # scheduled authoritative input, not guaranteed installed at receipt.
        for port in ports:
            wait_for(f"peer {port} advances beyond bootstrap", lambda port=port: request(port, "/state")["frame"] >= 5, 90)
        initial = dump_state("initial-host", ports[0])
        for client in clients:
            dump_state(f"initial-{client['name']}", client["port"])
        if len(initial) != args.players:
            raise RuntimeError(f"expected exactly {args.players} deterministic seats, got {len(initial)}")

        if args.players > 2:
            # Seats >= 2 adopt a stale frame-0 snapshot on this tree and
            # desync at the first hash boundaries, recovering via host
            # snapshot resync (their pending inputs are dropped by each
            # adoption). Wait until every client has clean hash agreement
            # past those bootstrap boundaries (frame >= 100 observed in
            # evidence) before driving commands, so the assertions below
            # measure command commit rather than bootstrap recovery. The
            # bootstrap desyncs remain counted in desync_count.
            wait_for("all clients settled hash agreement",
                     lambda: all(any(frame >= 100 for frame in hash_frames(log(c["log"])))
                                 for c in clients), 120)

        for port in ports:
            command(port, {"SetLockAlt": True})
        for client in clients:
            command(client["port"], "SelectAllPcs")
            command(client["port"], {"AssignQuickGroup": {"index": 0}})
            command(client["port"], "CrouchDown")
        wait_for("both seat commands committed on host" if args.players == 2
                 else f"all {args.players} seat commands committed on host",
                 lambda: [seat["is_lock_alt"] for seat in seats(request(ports[0], "/engine-dump"))] == [True] * args.players)

        def client_quick_groups_ready():
            view = seats(request(ports[0], "/engine-dump"))
            return len(view) == args.players and all(
                bool(seat["quick_select_groups"][0]) for seat in view[1:])
        wait_for("peer quick group committed on host" if args.players == 2
                 else "all client quick groups committed on host", client_quick_groups_ready)
        before = dump_state("before-reconnect-host", ports[0])
        for seat_view in before[1:]:
            if not seat_view["selection"] or not seat_view["quick_select_groups"][0]:
                raise RuntimeError("peer selection/quick-group command did not select real PCs")
        summary["checks"]["commands_from_both_seats"] = True
        summary["checks"]["commands_from_all_seats"] = True

        def freeze_probe(process, port, watch_logs, attempts):
            observed = False
            for attempt in range(attempts):
                os.kill(process.pid, signal.SIGSTOP)
                try:
                    with concurrent.futures.ThreadPoolExecutor(max_workers=1) as executor:
                        pending = executor.submit(command, port, {"SetLockAlt": attempt % 2 == 0})
                        # The freeze must exceed the peer prediction window
                        # (25 frames, ~1s at the 25 Hz tick) or the resumed
                        # host stamps the input in the peer's future and no
                        # rollback is elicited; shorter freezes observed
                        # none on the current tree.
                        time.sleep(1.25 + attempt * 0.25)
                        os.kill(process.pid, signal.SIGCONT)
                        pending.result(timeout=10)
                finally:
                    os.kill(process.pid, signal.SIGCONT)
                time.sleep(0.4)
                # Late-input evidence on the current tree: the peer logs
                # "multiplayer late input received ... late_by=N" when a
                # frozen-host input lands behind its predicted cursor
                # (and a "invalidated by rollback" hash miss); the older
                # "multiplayer rollback timing" telemetry line is still
                # accepted where that path is taken.
                if any(marker in log(path) for path in watch_logs
                       for marker in ("multiplayer rollback timing",
                                      "multiplayer late input received",
                                      "invalidated by rollback")):
                    observed = True
                    break
            return observed

        if args.players == 2:
            # Original probe, byte-for-byte in behavior: freeze the host,
            # submit a late input to it, watch the peer roll back.
            summary["checks"]["late_input_rollback_observed"] = freeze_probe(host, ports[0], [peer_log], 4)
            event("rollback_observation", observed=summary["checks"]["late_input_rollback_observed"])
        else:
            # Tier-2 rotation: freeze each production process in turn
            # (host first, then clients in seat order) and submit a late
            # input to the frozen peer; rollback may surface on any other.
            probes = []
            entries = [(peer_name(0), ports[0], host, host_log)] + [
                (c["name"], c["port"], c["process"], c["log"]) for c in clients]
            for name, port, process, path in entries:
                watch = [entry_log for entry_name, _p, _pr, entry_log in entries if entry_name != name]
                observed = freeze_probe(process, port, watch, 4 if name == "host" else 2)
                probes.append({"peer": name, "port": port, "rollback_observed": observed})
                event("freeze_probe", peer=name, port=port, rollback_observed=observed)
            summary["freeze_probes"] = probes
            summary["checks"]["late_input_rollback_observed"] = any(p["rollback_observed"] for p in probes)
            event("rollback_observation", observed=summary["checks"]["late_input_rollback_observed"])

        if args.observe_hashes_before_reconnect:
            client_logs = [c["log"] for c in clients]
            wait_for("pre-reconnect periodic hash agreement",
                     lambda: any(frame > 0 for path in client_logs for frame in hash_frames(log(path))), 90)
            summary["checks"]["pre_reconnect_periodic_hash_agreement"] = True
            dump_state("pre-periodic-host", ports[0])
            for client in clients:
                dump_state(f"pre-periodic-{client['name']}", client["port"])

        restarted_log = peer_log
        extra_logs = []
        if args.restart_process and args.players == 2:
            # Original same-install restart: the relaunched peer reuses
            # the "peer" isolation root (and therefore its durable
            # transport identity), then the synchronized step below
            # drives its in-process snapshot reconnect.
            stop_process_group(peer)
            children.remove(peer)
            event("peer_process_stopped", returncode=peer.returncode)
            time.sleep(0.5)
            peer, restarted_log = launch("renamed-peer", ports[1], connect, restart=True, root_name="peer")
            extra_logs.append(restarted_log)
            clients[0]["process"], clients[0]["log"] = peer, restarted_log
            wait_for("replacement process BeginSim", lambda: begun(log(restarted_log)), 60)
            if display:
                event("synthetic_replacement_briefing_return", windows=dismiss_briefings(display, evidence))

        start_offset = len(log(restarted_log))
        result = request(ports[0], "/step-forward", {"n": 4, "synchronized_multiplayer": True}, timeout=20)
        event("synchronized_host_step", response=result)
        if "error" in result:
            raise RuntimeError(f"host synchronized step rejected: {result}")
        wait_for("automatic transport reconnect", lambda: "client reconnected" in log(restarted_log)[start_offset:], 90)
        wait_for("replacement snapshot admission", lambda: begun(log(restarted_log)[start_offset:]), 90)
        summary["checks"]["in_process_snapshot_reconnect"] = True
        after = dump_state("post-reconnect-host", ports[0])
        for client in clients:
            dump_state(f"post-reconnect-{client['name']}", client["port"])
        seat_preserved = {
            seat: (after[seat]["selection"] == before[seat]["selection"]
                   and after[seat]["quick_select_groups"] == before[seat]["quick_select_groups"])
            for seat in range(1, args.players)}
        summary["seat_preservation_after_same_process_reconnect"] = {
            str(seat): preserved for seat, preserved in seat_preserved.items()}
        if len(after) != args.players or not seat_preserved[1]:
            raise RuntimeError("snapshot reconnect did not retain seat selection/groups")
        summary["checks"]["same_process_seat_preserved"] = True
        # Inputs submitted while the reconnected peer is still in
        # waiting_for_start are dropped by the start-gate transition;
        # only drive the peer once its frame has advanced past the
        # snapshot-adoption frame (admission running again).
        resumed_frame = request(ports[0], "/state")["frame"]
        wait_for("post-reconnect session running",
                 lambda: request(ports[1], "/state")["frame"] > resumed_frame, 90)
        command(ports[1], {"SetLockAlt": False})
        command(ports[1], "StandUp")
        wait_for("post-reconnect input committed", lambda: seats(request(ports[0], "/engine-dump"))[1]["is_lock_alt"] is False)
        summary["checks"]["post_reconnect_input"] = True

        if args.soak_seconds:
            # Tier-2 soak phase: round-robin benign commands from every
            # seat (host included) until the requested wall duration has
            # elapsed with all processes alive. Sim time is frames/25 Hz;
            # both are recorded so the claim is auditable from evidence.
            soak_started = time.monotonic()
            soak_frame_start = request(ports[0], "/state")["frame"]
            event("soak_start", requested_s=args.soak_seconds, frame=soak_frame_start)
            while time.monotonic() - soak_started < args.soak_seconds:
                dismiss_new_modals()
                for port in ports:
                    command(port, {"SetLockAlt": True})
                for client in clients:
                    command(client["port"], "SelectAllPcs")
                    command(client["port"], {"AssignQuickGroup": {"index": 0}})
                for name, process in [(peer_name(0), host)] + [(c["name"], c["process"]) for c in clients]:
                    if process.poll() is not None:
                        raise RuntimeError(f"{name} exited during soak (returncode {process.returncode})")
                event("soak_cycle", elapsed_s=round(time.monotonic() - soak_started, 3),
                      frame=request(ports[0], "/state")["frame"])
                time.sleep(5)
            soak_elapsed = time.monotonic() - soak_started
            soak_frame_end = request(ports[0], "/state")["frame"]
            summary["soak"] = {
                "requested_s": args.soak_seconds,
                "elapsed_s": round(soak_elapsed, 3),
                "frame_start": soak_frame_start,
                "frame_end": soak_frame_end,
                "sim_seconds_at_25hz": round((soak_frame_end - soak_frame_start) / 25, 1),
            }
            summary["checks"]["soak_duration_observed"] = soak_elapsed >= args.soak_seconds
            event("soak_complete", **summary["soak"])

        active_clients = list(clients)
        if args.restart_process and args.players > 2:
            # Tier-2 kill/relaunch: kill the last client and relaunch it
            # under a FRESH isolation root (fresh durable identity = new
            # transport owner). The parked seat keeps the roster full, so
            # the documented clean outcome is a host refusal and a
            # non-zero replacement exit (HARNESS H14); admission as a new
            # owner is also classified clean. Seat preservation is NOT
            # asserted for this path. What is asserted: the host survives,
            # the relaunch outcome is classified, and the surviving peers
            # resume periodic hash agreement past the kill frame.
            target = clients[-1]
            kill_frame = request(ports[0], "/state")["frame"]
            stop_process_group(target["process"])
            children.remove(target["process"])
            event("peer_process_stopped", peer=target["name"], port=target["port"],
                  returncode=target["process"].returncode, kill_frame=kill_frame)
            time.sleep(0.5)
            fresh_name = f"{target['name']}-restarted"
            relaunched, relaunched_log = launch(fresh_name, target["port"], connect,
                                                restart=True, root_name=fresh_name)
            extra_logs.append(relaunched_log)

            def relaunch_outcome():
                if relaunched.poll() is not None:
                    return "exited"
                if begun(log(relaunched_log)):
                    return "admitted"
                if f"already has its configured {args.players} players" in log(host_log):
                    return "refused"
                return None

            outcome = wait_for("relaunched client clean outcome (exit, refusal, or admission)",
                               relaunch_outcome, 60)
            summary["process_restart"] = {
                "peer": target["name"], "port": target["port"], "outcome": outcome,
                "returncode": relaunched.poll(), "fresh_identity_root": fresh_name,
                "kill_frame": kill_frame, "host_alive": host.poll() is None,
            }
            event("relaunch_outcome", **summary["process_restart"])
            summary["checks"]["process_restart_host_survived"] = host.poll() is None
            summary["checks"]["process_restart_clean_relaunch"] = outcome in ("exited", "refused", "admitted")
            active_clients = clients[:-1]
            survivor_logs = [host_log] + [c["log"] for c in active_clients]
            if outcome == "admitted":
                survivor_logs.append(relaunched_log)
                active_clients = active_clients + [{"seat": target["seat"], "name": fresh_name,
                                                    "port": target["port"], "process": relaunched,
                                                    "log": relaunched_log}]
            wait_for("survivor hash reconciliation after process restart",
                     lambda: any(frame > kill_frame for path in survivor_logs
                                 for frame in hash_frames(log(path))), 90)
            summary["checks"]["process_restart_survivor_hash_reconciliation"] = True

        dump_state("final-host", ports[0])
        for client in active_clients:
            dump_state(f"final-{client['name']}", client["port"])
        post_input_frame = request(ports[0], "/state")["frame"]
        event("post_input_hash_boundary", frame=post_input_frame)
        if args.players == 2:
            wait_for("post-input periodic hash agreement", lambda: any(int(frame) > post_input_frame for frame in re.findall(r"multiplayer hash OK frame=(\d+)", log(restarted_log)[start_offset:])), 90)
        else:
            final_logs = [host_log] + [c["log"] for c in active_clients] + extra_logs
            wait_for("post-input periodic hash agreement",
                     lambda: any(frame > post_input_frame for path in final_logs
                                 for frame in hash_frames(log(path))), 90)
        summary["checks"]["post_input_hash_agreement"] = True
        all_logs = "".join(log(path) for path in dict.fromkeys(
            [host_log, peer_log] + [c["log"] for c in clients] + extra_logs))
        summary["hash_ok_count"] = all_logs.count("multiplayer hash OK")
        summary["hash_ok_frames"] = sorted(set(map(int, re.findall(r"multiplayer hash OK frame=(\d+)", all_logs))))
        summary["desync_count"] = all_logs.count("multiplayer DESYNC")
        summary["rollback_count"] = all_logs.count("multiplayer rollback timing")
        summary["missed_hash_comparisons"] = all_logs.count("multiplayer hash comparison missed")
        summary["checks"]["periodic_hash_agreement_observed"] = summary["hash_ok_count"] > 0
        summary["checks"]["no_desync_reported"] = summary["desync_count"] == 0
        summary["completed"] = True
        if not all(summary["checks"].values()):
            raise RuntimeError("one or more live coverage checks were not established")
    except Exception as error:
        failure(summary, error)
        summary["traceback"] = traceback.format_exc()
        event("failure", error=str(error))
    finally:
        signal.alarm(0)
        signal.signal(signal.SIGINT, signal.SIG_IGN)
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        finish_children(children, summary)
        summary["elapsed_s"] = round(time.monotonic() - started, 3)
        (evidence / "summary.json").write_text(json.dumps(summary, indent=2))
        event("summary", summary=summary)
        for handle in opened:
            handle.close()
    return 0 if summary.get("completed") else 1


if __name__ == "__main__":
    raise SystemExit(main())
