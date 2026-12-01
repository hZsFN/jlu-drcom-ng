"""核心退出后窗口的去向：跟着走，还是把它拉回来。

托盘图标属于 drcomd，不属于窗口。所以从托盘菜单退出时，退的是核心——窗口如果
留在原地，就成了一个既没有托盘、也认证不了的空壳，「托盘退出后台还有
JLU-DrCOM-NG.exe 残留」正是这么来的。反过来，核心自己崩掉时没人要求退出，
那就该尝试重启，而不是把窗口也带走。
"""

from __future__ import annotations

import threading

import pytest


@pytest.fixture
def engine(temp_data_dir):
    from drcom.config import Account, AppConfig
    from drcom.logbus import LogBus
    from drcom.remote_engine import RemoteEngine

    log = LogBus(log_dir=temp_data_dir / "logs", level="WARNING")
    config = AppConfig()
    account = Account(account="20000000", mac="AA:BB:CC:DD:EE:FF")
    instance = RemoteEngine(config=config, account=account, password="x", log=log)
    yield instance
    instance._stop.set()


def _collect(engine) -> list:
    events: list = []
    engine.subscribe(events.append)
    return events


def _dead_core(engine, exit_code):
    """Make /status answer nothing, as a daemon that already left would."""

    class FakeProcess:
        def poll(self):
            return exit_code

    engine._process = FakeProcess()


def test_a_zero_exit_code_means_the_tray_was_used(engine, monkeypatch) -> None:
    from drcom import remote_engine

    monkeypatch.setattr(remote_engine, "_request", lambda *a, **k: None)
    events = _collect(engine)
    _dead_core(engine, 0)
    engine._poll_loop()

    assert len(events) == 1
    gone = events[0]
    assert gone.kind == "core_gone", "泛化的 fatal 分不出「用户主动退出」和「核心崩了」"
    assert gone.payload["exit_code"] == 0
    assert "托盘" in gone.detail


def test_a_non_zero_exit_code_is_a_crash(engine, monkeypatch) -> None:
    from drcom import remote_engine

    monkeypatch.setattr(remote_engine, "_request", lambda *a, **k: None)
    events = _collect(engine)
    _dead_core(engine, 9)
    engine._poll_loop()

    assert events[0].payload["exit_code"] == 9
    assert "异常退出" in events[0].detail


def test_a_core_we_never_started_has_no_exit_code(engine, monkeypatch) -> None:
    """An already-resident core belongs to someone else's launch."""
    from drcom import remote_engine

    monkeypatch.setattr(remote_engine, "_request", lambda *a, **k: None)
    events = _collect(engine)
    engine._process = None
    engine._poll_loop()

    assert events[0].payload["exit_code"] is None
    assert "已退出" in events[0].detail


def test_the_exit_code_is_read_not_assumed(engine) -> None:
    class NotYetReaped:
        def poll(self):
            return None

    engine._process = NotYetReaped()
    assert engine._daemon_exit_code() is None


def test_polling_stops_after_the_core_is_gone(engine, monkeypatch) -> None:
    """Returning ends the thread; leaving it looping would spin on a dead port."""
    from drcom import remote_engine

    calls = {"n": 0}

    def counting(*a, **k):
        calls["n"] += 1
        return None

    monkeypatch.setattr(remote_engine, "_request", counting)
    _dead_core(engine, 0)
    engine._poll_loop()
    assert calls["n"] == 1


def test_the_ui_quits_the_program_on_a_deliberate_tray_exit() -> None:
    """A window left behind has no tray and cannot authenticate."""
    from drcom.ui import app as ui_app

    recorded: dict = {}

    class FakeApp:
        _flash = lambda self, message, ok=True: recorded.setdefault("flash", message)
        _set_alert = lambda self, *a, **k: recorded.setdefault("alert", a)
        _quit = lambda self, deliberate=True: recorded.setdefault("quit", deliberate)

    event = type("E", (), {"payload": {"exit_code": 0}, "message": "x", "detail": "d"})()
    ui_app.DrcomApp._on_core_gone(FakeApp(), event)
    assert recorded["quit"] is True


def test_a_crashed_core_asks_the_watchdog_for_a_restart() -> None:
    """退出时不留停止标记，看门狗才会把程序拉回来。"""
    from drcom.ui import app as ui_app

    recorded: dict = {}

    class FakeEngine:
        is_running = False

        def restart_daemon(self):
            recorded["restart"] = True

    class FakeApp:
        controller = type("C", (), {"engine": FakeEngine(), "log": type("L", (), {"error": lambda *a, **k: None})()})()
        palette = type("P", (), {"danger": "red", "amber": "amber"})()
        _set_alert = lambda self, *a, **k: None
        _quit = lambda self, deliberate=True: recorded.setdefault("quit", deliberate)

    event = type("E", (), {"payload": {"exit_code": 9}, "message": "核心没了", "detail": "d"})()
    ui_app.DrcomApp._on_core_gone(FakeApp(), event)
    assert recorded["restart"] is True, "核心崩溃时先尝试把它拉回来"
    assert recorded["quit"] is False, "重启失败才退出，而且不能写停止标记"


def test_attached_daemon_intentional_shutdown_via_flag_exits_ui(temp_data_dir, monkeypatch) -> None:
    """An already-running drcomd (self._process is None) still signals tray quit via flag."""
    import json
    import time

    from drcom import remote_engine
    from drcom.config import Account, AppConfig
    from drcom.logbus import LogBus
    from drcom.ui import app as ui_app

    cfg_path = temp_data_dir / "config.json"
    log = LogBus(log_dir=temp_data_dir / "logs", level="WARNING")
    eng = remote_engine.RemoteEngine(
        config=AppConfig(),
        account=Account(account="20000000", mac="AA:BB:CC:DD:EE:FF"),
        password="x",
        log=log,
        config_path=cfg_path,
    )
    eng._process = None  # attached to an already-resident core
    eng._core_pid = 4321
    (temp_data_dir / "core-shutdown.flag").write_text(
        json.dumps(
            {
                "intentional": True,
                "reason": "tray_quit",
                "api_port": 61441,
                "pid": 4321,
                "timestamp": time.time(),
            }
        ),
        encoding="utf-8",
    )
    monkeypatch.setattr(remote_engine, "_request", lambda *a, **k: None)
    events = _collect(eng)
    eng._poll_loop()

    assert len(events) == 1
    gone = events[0]
    assert gone.kind == "core_gone"
    assert gone.payload["exit_code"] is None
    assert gone.payload["intentional"] is True
    assert gone.payload["shutdown_reason"] == "tray_quit"
    assert "托盘" in gone.detail

    recorded: dict = {}

    class FakeApp:
        _flash = lambda self, message, ok=True: recorded.setdefault("flash", message)
        _set_alert = lambda self, *a, **k: recorded.setdefault("alert", a)
        _quit = lambda self, deliberate=True: recorded.setdefault("quit", deliberate)

    ui_app.DrcomApp._on_core_gone(FakeApp(), gone)
    assert recorded["quit"] is True


def test_status_shutting_down_flag_emits_intentional_core_gone(temp_data_dir, monkeypatch) -> None:
    """If /status reports shutting_down=true, UI quits immediately without restarting."""
    from drcom import remote_engine
    from drcom.config import Account, AppConfig
    from drcom.logbus import LogBus

    log = LogBus(log_dir=temp_data_dir / "logs", level="WARNING")
    eng = remote_engine.RemoteEngine(
        config=AppConfig(),
        account=Account(account="20000000", mac="AA:BB:CC:DD:EE:FF"),
        password="x",
        log=log,
        config_path=temp_data_dir / "config.json",
    )
    monkeypatch.setattr(
        remote_engine,
        "_request",
        lambda *a, **k: {
            "state": "online",
            "online": True,
            "pid": 777,
            "shutting_down": True,
            "shutdown_reason": "api_shutdown",
        },
    )
    events = _collect(eng)
    eng._poll_loop()

    assert len(events) == 1
    gone = events[0]
    assert gone.kind == "core_gone"
    assert gone.payload["intentional"] is True
    assert gone.payload["shutdown_reason"] == "api_shutdown"
    assert eng._core_is_gone is True


def test_stale_shutdown_flag_does_not_mask_crash(temp_data_dir, monkeypatch) -> None:
    """A flag from an older PID or earlier timestamp must not disguise a crash."""
    import json
    import time

    from drcom import remote_engine
    from drcom.config import Account, AppConfig
    from drcom.logbus import LogBus

    cfg_path = temp_data_dir / "config.json"
    log = LogBus(log_dir=temp_data_dir / "logs", level="WARNING")
    eng = remote_engine.RemoteEngine(
        config=AppConfig(),
        account=Account(account="20000000", mac="AA:BB:CC:DD:EE:FF"),
        password="x",
        log=log,
        config_path=cfg_path,
    )
    eng._process = None
    eng._core_pid = 9999
    (temp_data_dir / "core-shutdown.flag").write_text(
        json.dumps(
            {
                "intentional": True,
                "reason": "tray_quit",
                "pid": 1111,
                "timestamp": time.time(),
            }
        ),
        encoding="utf-8",
    )
    monkeypatch.setattr(remote_engine, "_request", lambda *a, **k: None)
    events = _collect(eng)
    eng._poll_loop()

    assert events[0].payload["intentional"] is False


def test_core_gone_skips_redundant_logout_and_shutdown_http(engine, monkeypatch) -> None:
    """Once drcomd is known gone, stop/shutdown_daemon should not stall on closed loopback ports."""
    from drcom import remote_engine

    calls: list[str] = []

    def fake_request(port, path, *a, **k):
        calls.append(path)
        return None

    monkeypatch.setattr(remote_engine, "_request", fake_request)
    _dead_core(engine, 0)
    engine._poll_loop()
    assert calls == ["/status"]

    calls.clear()
    engine.stop()
    engine.shutdown_daemon()
    assert calls == []


def test_core_gone_while_headless_or_starting_triggers_quit() -> None:
    from drcom.controller import ControllerEvent
    from drcom.engine import EngineEvent, EngineState
    from drcom.ui import app as ui_app

    quit_calls: list[bool] = []

    class FakeApp:
        page = None
        _quit = lambda self, deliberate=True: quit_calls.append(deliberate)
        _notify_engine_headless = lambda self, ev: quit_calls.append(False)

    ev = ControllerEvent(
        kind="engine",
        engine_event=EngineEvent(
            kind="core_gone",
            state=EngineState.FATAL,
            message="原生核心已退出",
            payload={"exit_code": None, "intentional": True, "shutdown_reason": "tray_quit"},
        ),
    )
    ui_app.DrcomApp._on_controller_event(FakeApp(), ev)
    assert quit_calls == [True]


def test_switching_off_native_core_stops_poll_before_shutdown_daemon(controller, monkeypatch) -> None:
    from drcom.config import Account
    from drcom.engine import OfflineReason

    order: list[str] = []

    class FakeRemote:
        is_running = True
        config = controller.config
        account = Account(account="2023", mac="AA:BB:CC:DD:EE:FF")

        def stop(self, *, reason=OfflineReason.USER_LOGOUT):
            order.append("stop")
            self.is_running = False

        def join(self, timeout=2.5):
            order.append("join")
            return True

        def shutdown_daemon(self):
            order.append("shutdown_daemon")

    monkeypatch.setattr("drcom.remote_engine.RemoteEngine", FakeRemote)
    controller.engine = FakeRemote()
    controller.config.auth.native_core = False
    ok, _ = controller.apply_auth_settings(reconnect_if_needed=False)
    assert ok is True
    assert order == ["stop", "join", "shutdown_daemon"]


def test_live_drcomd_shutdown_writes_flag_and_clears_on_restart(temp_data_dir, monkeypatch) -> None:
    """Exercise real drcomd binary /status + /shutdown + core-shutdown.flag lifecycle."""
    import json
    import socket
    import subprocess
    import time
    import urllib.request

    from drcom import remote_engine
    from drcom.config import Account, ConfigStore

    exe = remote_engine.daemon_path()
    if exe is None:
        pytest.skip("drcomd binary not built")

    def free_port() -> int:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
            s.bind(("127.0.0.1", 0))
            return s.getsockname()[1]

    store = ConfigStore(temp_data_dir)
    acc = Account(account="2023000001", mac="AA:BB:CC:DD:EE:FF")
    store.config.accounts = [acc]
    store.config.active_account_id = acc.id
    store.config.auth.server = "127.0.0.1"
    store.config.auth.port = free_port()
    store.config.auth.bind_port = free_port()
    store.config.auth.timeout_ms = 500
    store.set_password(acc.id, "testpass")
    store.save()

    api_port = free_port()
    cfg_path = temp_data_dir / "config.json"
    token_path = temp_data_dir / "core-token.txt"
    flag_path = temp_data_dir / "core-shutdown.flag"

    # Seed a stale flag to verify drcomd clears it on startup.
    flag_path.write_text('{"intentional":true,"reason":"stale"}', encoding="utf-8")

    proc = subprocess.Popen(
        [
            str(exe),
            "--config", str(cfg_path),
            "--token-file", str(token_path),
            "--api-port", str(api_port),
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        deadline = time.time() + 5.0
        status = None
        while time.time() < deadline:
            try:
                with urllib.request.urlopen(f"http://127.0.0.1:{api_port}/status", timeout=0.5) as r:
                    status = json.loads(r.read().decode("utf-8"))
                    break
            except Exception:
                time.sleep(0.1)
        assert status is not None, "drcomd did not answer /status"
        assert status["pid"] == proc.pid
        assert status["shutting_down"] is False
        assert not flag_path.exists(), "drcomd must clear stale core-shutdown.flag on start"

        token = token_path.read_text(encoding="utf-8").strip()
        req = urllib.request.Request(
            f"http://127.0.0.1:{api_port}/shutdown",
            headers={"X-DrCOM-Token": token},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=2.0) as r:
            resp = json.loads(r.read().decode("utf-8"))
        assert resp.get("ok") is True

        rc = proc.wait(timeout=5.0)
        assert rc == 0
        assert flag_path.is_file(), "drcomd /shutdown must write core-shutdown.flag"
        flag = json.loads(flag_path.read_text(encoding="utf-8"))
        assert flag["intentional"] is True
        assert flag["reason"] == "api_shutdown"
        assert flag["pid"] == proc.pid
        assert flag["api_port"] == api_port
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=2.0)
