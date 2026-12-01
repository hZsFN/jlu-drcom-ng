"""Single-instance guard and login autostart helpers.

Repeated launches are a real failure mode here: the second instance cannot bind
61440 and reports a confusing error (spec 6.2).  So we take a named lock first
and, when another instance is already running, surface *that* fact rather than
a port error.
"""

from __future__ import annotations

import os
import select
import socket
import subprocess
import sys
import tempfile
import threading
from pathlib import Path
from typing import Callable

__all__ = [
    "InstanceWakeListener",
    "SingleInstance",
    "autostart_command",
    "disable_autostart",
    "enable_autostart",
    "is_autostart_enabled",
    "open_in_file_manager",
    "open_url",
    "wake_existing_instance",
]

IS_WINDOWS = sys.platform == "win32"

_MUTEX_NAME = "Global\\JLU-DrCOM-NG-SingleInstance"
_WAKE_EVENT_NAME = "Global\\JLU-DrCOM-NG-WakeUI"
_WAKE_EVENT_LOCAL_NAME = "Local\\JLU-DrCOM-NG-WakeUI"
_WAKE_WINDOW_MESSAGE = "JLU-DrCOM-NG-WakeUI"
_RUN_KEY = r"Software\Microsoft\Windows\CurrentVersion\Run"
_RUN_VALUE = "JLU-DrCOM-NG"
_DESKTOP_FILE = "jlu-drcom-ng.desktop"


class SingleInstance:
    """A cross-platform "only one of me" lock.

    On Windows this is a named mutex (released automatically if the process
    dies), elsewhere an ``O_EXCL`` lock file whose PID is checked for liveness.
    """

    def __init__(self, name: str = _MUTEX_NAME) -> None:
        self.name = name
        self._handle = None
        self._lock_fd: int | None = None
        self._lock_path: Path | None = None
        self.already_running = False

    def acquire(self) -> bool:
        """Return ``True`` if we are the first instance."""
        if IS_WINDOWS:
            return self._acquire_windows()
        return self._acquire_posix()

    def _acquire_windows(self) -> bool:
        import ctypes

        ERROR_ALREADY_EXISTS = 183
        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel32.CreateMutexW.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_wchar_p]
        kernel32.CreateMutexW.restype = ctypes.c_void_p

        ctypes.set_last_error(0)
        handle = kernel32.CreateMutexW(None, 0, self.name)
        last_error = ctypes.get_last_error()
        if not handle:
            # Mutex creation failed for an unrelated reason — do not block the app.
            return True
        self._handle = handle
        self.already_running = last_error == ERROR_ALREADY_EXISTS
        return not self.already_running

    def _posix_lock_path(self) -> Path:
        runtime_dir = os.environ.get("XDG_RUNTIME_DIR", "").strip()
        if runtime_dir:
            candidate = Path(runtime_dir)
            if candidate.is_dir() and os.access(candidate, os.W_OK | os.X_OK):
                return candidate / "jlu-drcom-ng.lock"
        return Path(tempfile.gettempdir()) / "jlu-drcom-ng.lock"

    def _acquire_posix(self) -> bool:
        path = self._posix_lock_path()
        self._lock_path = path
        try:
            import fcntl
        except ImportError:
            fcntl = None  # type: ignore[assignment]

        if fcntl is not None:
            fd = os.open(path, os.O_CREAT | os.O_RDWR, 0o600)
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                os.close(fd)
                self.already_running = True
                return False
            except OSError:
                os.close(fd)
                return True
            try:
                os.ftruncate(fd, 0)
                os.lseek(fd, 0, os.SEEK_SET)
                os.write(fd, str(os.getpid()).encode("ascii"))
            except OSError:
                pass
            self._lock_fd = fd
            return True

        if path.exists():
            try:
                pid = int(path.read_text(encoding="utf-8").strip() or "0")
            except (OSError, ValueError):
                pid = 0
            if pid and _pid_alive(pid):
                self.already_running = True
                return False
            try:
                path.unlink()
            except OSError:
                pass
        try:
            fd = os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
            os.write(fd, str(os.getpid()).encode("ascii"))
            os.close(fd)
        except FileExistsError:
            self.already_running = True
            return False
        return True

    def release(self) -> None:
        if IS_WINDOWS and self._handle:
            import ctypes

            ctypes.WinDLL("kernel32", use_last_error=True).CloseHandle(ctypes.c_void_p(self._handle))
            self._handle = None
        if self._lock_fd is not None:
            try:
                os.close(self._lock_fd)
            except OSError:
                pass
            self._lock_fd = None
            return
        if not IS_WINDOWS and self._lock_path and self._lock_path.exists():
            try:
                self._lock_path.unlink()
            except OSError:
                pass

    def __enter__(self) -> "SingleInstance":
        self.acquire()
        return self

    def __exit__(self, *exc_info) -> None:
        self.release()


def _pid_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except OSError:
        return False
    except ProcessLookupError:
        return False
    return True


def _posix_wake_path(lock_path: Path | None = None) -> Path:
    if lock_path is not None:
        return Path(lock_path).with_suffix(".sock")
    runtime_dir = os.environ.get("XDG_RUNTIME_DIR", "").strip()
    if runtime_dir:
        candidate = Path(runtime_dir)
        if candidate.is_dir() and os.access(candidate, os.W_OK | os.X_OK):
            return candidate / "jlu-drcom-ng.sock"
    return Path(tempfile.gettempdir()) / "jlu-drcom-ng.sock"


def _win32_kernel32():
    import ctypes

    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    k32.CreateEventW.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_wchar_p]
    k32.CreateEventW.restype = ctypes.c_void_p
    k32.OpenEventW.argtypes = [ctypes.c_uint, ctypes.c_int, ctypes.c_wchar_p]
    k32.OpenEventW.restype = ctypes.c_void_p
    k32.SetEvent.argtypes = [ctypes.c_void_p]
    k32.SetEvent.restype = ctypes.c_int
    k32.WaitForMultipleObjects.argtypes = [
        ctypes.c_uint,
        ctypes.POINTER(ctypes.c_void_p),
        ctypes.c_int,
        ctypes.c_uint,
    ]
    k32.WaitForMultipleObjects.restype = ctypes.c_uint
    k32.CloseHandle.argtypes = [ctypes.c_void_p]
    k32.CloseHandle.restype = ctypes.c_int
    return k32


def _wake_windows_window() -> bool:
    """Find and bring forward an existing Flet/Flutter DrCOM UI window."""
    if not IS_WINDOWS:
        return False
    import ctypes

    user32 = ctypes.WinDLL("user32", use_last_error=True)
    enum_cb_t = ctypes.WINFUNCTYPE(ctypes.c_int, ctypes.c_void_p, ctypes.c_ssize_t)
    user32.EnumWindows.argtypes = [enum_cb_t, ctypes.c_ssize_t]
    user32.EnumWindows.restype = ctypes.c_int
    user32.GetClassNameW.argtypes = [ctypes.c_void_p, ctypes.c_wchar_p, ctypes.c_int]
    user32.GetClassNameW.restype = ctypes.c_int
    user32.GetWindowTextW.argtypes = [ctypes.c_void_p, ctypes.c_wchar_p, ctypes.c_int]
    user32.GetWindowTextW.restype = ctypes.c_int
    user32.GetWindowThreadProcessId.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_uint)]
    user32.GetWindowThreadProcessId.restype = ctypes.c_uint
    user32.AllowSetForegroundWindow.argtypes = [ctypes.c_uint]
    user32.AllowSetForegroundWindow.restype = ctypes.c_int
    user32.RegisterWindowMessageW.argtypes = [ctypes.c_wchar_p]
    user32.RegisterWindowMessageW.restype = ctypes.c_uint
    user32.PostMessageW.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_size_t, ctypes.c_ssize_t]
    user32.PostMessageW.restype = ctypes.c_int
    user32.IsIconic.argtypes = [ctypes.c_void_p]
    user32.IsIconic.restype = ctypes.c_int
    user32.ShowWindow.argtypes = [ctypes.c_void_p, ctypes.c_int]
    user32.ShowWindow.restype = ctypes.c_int
    user32.SetForegroundWindow.argtypes = [ctypes.c_void_p]
    user32.SetForegroundWindow.restype = ctypes.c_int

    matches: list[tuple[int, int]] = []
    cls_buf = ctypes.create_unicode_buffer(128)
    title_buf = ctypes.create_unicode_buffer(256)

    @enum_cb_t
    def _cb(hwnd, _lparam):
        if user32.GetClassNameW(hwnd, cls_buf, 128) <= 0:
            return 1
        if cls_buf.value != "FLUTTER_RUNNER_WIN32_WINDOW":
            return 1
        if user32.GetWindowTextW(hwnd, title_buf, 256) <= 0:
            return 1
        title = title_buf.value
        if title.startswith("JLU DrCOM") or title == "jlu_drcom_app":
            pid = ctypes.c_uint(0)
            user32.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
            matches.append((int(hwnd), int(pid.value)))
            return 0
        return 1

    user32.EnumWindows(_cb, 0)
    if not matches:
        return False

    hwnd, pid = matches[0]
    if pid:
        user32.AllowSetForegroundWindow(pid)
    wm_wake = user32.RegisterWindowMessageW(_WAKE_WINDOW_MESSAGE)
    if wm_wake:
        user32.PostMessageW(hwnd, wm_wake, 0, 0)
    SW_SHOW = 5
    SW_RESTORE = 9
    user32.ShowWindow(hwnd, SW_RESTORE if user32.IsIconic(hwnd) else SW_SHOW)
    user32.SetForegroundWindow(hwnd)
    return True


def wake_existing_instance(
    *,
    event_name: str | None = None,
    socket_path: Path | None = None,
    restore_window: bool = True,
) -> bool:
    """Signal an already-running UI instance to show/focus its window."""
    if IS_WINDOWS:
        EVENT_MODIFY_STATE = 0x0002
        k32 = _win32_kernel32()
        candidates = (
            [event_name]
            if event_name is not None
            else [_WAKE_EVENT_NAME, _WAKE_EVENT_LOCAL_NAME]
        )
        woken = False
        for cand in candidates:
            if not cand:
                continue
            handle = k32.OpenEventW(EVENT_MODIFY_STATE, 0, cand)
            if handle:
                try:
                    if k32.SetEvent(handle):
                        woken = True
                finally:
                    k32.CloseHandle(handle)
                break
        restored = _wake_windows_window() if restore_window else False
        return bool(woken or restored)

    target = Path(socket_path) if socket_path is not None else _posix_wake_path()
    af_unix = getattr(socket, "AF_UNIX", None)
    if af_unix is None or not target.exists():
        return False
    sock = socket.socket(af_unix, socket.SOCK_STREAM)
    try:
        sock.settimeout(0.6)
        sock.connect(str(target))
        sock.sendall(b"SHOW\n")
        try:
            sock.recv(16)
        except OSError:
            pass
        return True
    except OSError:
        return False
    finally:
        try:
            sock.close()
        except OSError:
            pass


class InstanceWakeListener:
    """Background wake listener owned by the primary GUI process."""

    def __init__(
        self,
        on_wake: Callable[[], None],
        *,
        event_name: str | None = None,
        socket_path: Path | None = None,
    ) -> None:
        self.on_wake = on_wake
        self.event_name = event_name
        self.socket_path = Path(socket_path) if socket_path is not None else None
        self._thread: threading.Thread | None = None
        self._stopped = threading.Event()
        self._win_wake_handle = None
        self._win_stop_handle = None
        self._posix_sock: socket.socket | None = None
        self._posix_sock_path: Path | None = None
        self._posix_pipe_r: int | None = None
        self._posix_pipe_w: int | None = None

    def start(self) -> bool:
        if self._thread is not None and self._thread.is_alive():
            return True
        self._stopped.clear()
        if IS_WINDOWS:
            return self._start_windows()
        return self._start_posix()

    def _invoke(self) -> None:
        try:
            self.on_wake()
        except Exception:
            pass

    def _start_windows(self) -> bool:
        import ctypes

        k32 = _win32_kernel32()
        candidates = (
            [self.event_name]
            if self.event_name is not None
            else [_WAKE_EVENT_NAME, _WAKE_EVENT_LOCAL_NAME]
        )
        wake_h = None
        for cand in candidates:
            if not cand:
                continue
            wake_h = k32.CreateEventW(None, 0, 0, cand)
            if wake_h:
                break
        if not wake_h:
            return False
        stop_h = k32.CreateEventW(None, 1, 0, None)
        if not stop_h:
            k32.CloseHandle(wake_h)
            return False

        self._win_wake_handle = wake_h
        self._win_stop_handle = stop_h

        def _loop() -> None:
            WAIT_OBJECT_0 = 0
            INFINITE = 0xFFFFFFFF
            handles = (ctypes.c_void_p * 2)(stop_h, wake_h)
            while not self._stopped.is_set():
                rc = k32.WaitForMultipleObjects(2, handles, 0, INFINITE)
                if rc == WAIT_OBJECT_0 + 1:
                    self._invoke()
                else:
                    break

        self._thread = threading.Thread(target=_loop, name="drcom-wake-listener", daemon=True)
        self._thread.start()
        return True

    def _start_posix(self) -> bool:
        af_unix = getattr(socket, "AF_UNIX", None)
        if af_unix is None:
            return False
        path = self.socket_path or _posix_wake_path()
        try:
            path.parent.mkdir(parents=True, exist_ok=True)
            if path.exists():
                path.unlink()
        except OSError:
            pass

        srv = socket.socket(af_unix, socket.SOCK_STREAM)
        try:
            srv.bind(str(path))
            os.chmod(path, 0o600)
            srv.listen(4)
            srv.setblocking(False)
        except OSError:
            try:
                srv.close()
            except OSError:
                pass
            return False

        r_fd, w_fd = os.pipe()
        self._posix_sock = srv
        self._posix_sock_path = path
        self._posix_pipe_r = r_fd
        self._posix_pipe_w = w_fd

        def _loop() -> None:
            while not self._stopped.is_set():
                try:
                    readable, _, _ = select.select([srv, r_fd], [], [], 1.0)
                except (OSError, ValueError):
                    break
                if r_fd in readable or self._stopped.is_set():
                    break
                if srv in readable:
                    try:
                        conn, _ = srv.accept()
                    except OSError:
                        continue
                    try:
                        conn.settimeout(0.5)
                        data = conn.recv(64)
                        if b"SHOW" in data or not data:
                            conn.sendall(b"OK\n")
                            self._invoke()
                    except OSError:
                        pass
                    finally:
                        try:
                            conn.close()
                        except OSError:
                            pass

        self._thread = threading.Thread(target=_loop, name="drcom-wake-listener", daemon=True)
        self._thread.start()
        return True

    def stop(self) -> None:
        self._stopped.set()
        if IS_WINDOWS:
            if self._win_stop_handle:
                try:
                    _win32_kernel32().SetEvent(self._win_stop_handle)
                except Exception:
                    pass
        else:
            if self._posix_pipe_w is not None:
                try:
                    os.write(self._posix_pipe_w, b"x")
                except OSError:
                    pass

        thread = self._thread
        if thread is not None and thread.is_alive():
            thread.join(timeout=1.5)
        self._thread = None

        if IS_WINDOWS:
            k32 = _win32_kernel32()
            for attr in ("_win_wake_handle", "_win_stop_handle"):
                handle = getattr(self, attr)
                if handle:
                    try:
                        k32.CloseHandle(handle)
                    except Exception:
                        pass
                    setattr(self, attr, None)
        else:
            if self._posix_sock is not None:
                try:
                    self._posix_sock.close()
                except OSError:
                    pass
                self._posix_sock = None
            for attr in ("_posix_pipe_r", "_posix_pipe_w"):
                fd = getattr(self, attr)
                if fd is not None:
                    try:
                        os.close(fd)
                    except OSError:
                        pass
                    setattr(self, attr, None)
            if self._posix_sock_path is not None:
                try:
                    self._posix_sock_path.unlink(missing_ok=True)
                except OSError:
                    pass
                self._posix_sock_path = None


# --------------------------------------------------------------------------
# Autostart
# --------------------------------------------------------------------------
def _launch_command(*, minimized: bool = True, with_watchdog: bool = False) -> str:
    """The command line to register for autostart.

    With *with_watchdog* the entry starts the supervisor instead of the client,
    so a crash at boot is recovered from as well.
    """
    if getattr(sys, "frozen", False):
        exe = f'"{Path(sys.executable).resolve()}"'
    else:
        entry = Path(__file__).resolve().parent.parent / "main.py"
        exe = f'"{Path(sys.executable).resolve()}" "{entry}"'
    parts = [exe]
    if with_watchdog:
        parts.append("--watchdog")
    parts.append("--autostart")
    if minimized:
        parts.append("--minimized")
    return " ".join(parts)


def autostart_command(*, minimized: bool = True, with_watchdog: bool = False) -> str:
    return _launch_command(minimized=minimized, with_watchdog=with_watchdog)


def autostart_uses_watchdog() -> bool:
    """Whether the registered autostart entry starts the supervisor."""
    command = current_autostart_command()
    return "--watchdog" in command


def current_autostart_command() -> str:
    """The registered autostart command line, or "" if there is none."""
    if IS_WINDOWS:
        import winreg

        try:
            with winreg.OpenKey(winreg.HKEY_CURRENT_USER, _RUN_KEY) as key:
                return str(winreg.QueryValueEx(key, _RUN_VALUE)[0])
        except OSError:
            return ""
    path = Path.home() / ".config" / "autostart" / _DESKTOP_FILE
    try:
        for line in path.read_text(encoding="utf-8").splitlines():
            if line.startswith("Exec="):
                return line[5:].strip()
    except OSError:
        pass
    return ""


def is_autostart_enabled() -> bool:
    if IS_WINDOWS:
        import winreg

        try:
            with winreg.OpenKey(winreg.HKEY_CURRENT_USER, _RUN_KEY) as key:
                winreg.QueryValueEx(key, _RUN_VALUE)
            return True
        except OSError:
            return False
    return (Path.home() / ".config" / "autostart" / _DESKTOP_FILE).exists()


def enable_autostart(
    *, minimized: bool = True, with_watchdog: bool = False
) -> tuple[bool, str]:
    command = _launch_command(minimized=minimized, with_watchdog=with_watchdog)
    if IS_WINDOWS:
        import winreg

        try:
            with winreg.CreateKey(winreg.HKEY_CURRENT_USER, _RUN_KEY) as key:
                winreg.SetValueEx(key, _RUN_VALUE, 0, winreg.REG_SZ, command)
            return True, f"已写入开机自启：HKCU\\{_RUN_KEY}\\{_RUN_VALUE}"
        except OSError as exc:
            return False, f"写入注册表失败：{exc}"

    path = Path.home() / ".config" / "autostart" / _DESKTOP_FILE
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(
            "[Desktop Entry]\n"
            "Type=Application\n"
            "Name=JLU DrCOM NG\n"
            "Comment=吉林大学校园网认证客户端\n"
            f"Exec={command}\n"
            "X-GNOME-Autostart-enabled=true\n"
            "Terminal=false\n",
            encoding="utf-8",
        )
        return True, f"已写入 {path}"
    except OSError as exc:
        return False, f"写入 {path} 失败：{exc}"


def disable_autostart() -> tuple[bool, str]:
    if IS_WINDOWS:
        import winreg

        try:
            with winreg.OpenKey(winreg.HKEY_CURRENT_USER, _RUN_KEY, 0, winreg.KEY_SET_VALUE) as key:
                winreg.DeleteValue(key, _RUN_VALUE)
            return True, "已取消开机自启"
        except FileNotFoundError:
            return True, "本来就没有设置开机自启"
        except OSError as exc:
            return False, f"删除注册表值失败：{exc}"

    path = Path.home() / ".config" / "autostart" / _DESKTOP_FILE
    try:
        path.unlink(missing_ok=True)
        return True, "已取消开机自启"
    except OSError as exc:
        return False, f"删除 {path} 失败：{exc}"


def open_url(url: str) -> None:
    """Hand *url* to the user's default browser.

    ``os.startfile`` routes through the shell association, which is what makes
    the default browser (whatever it is) open instead of a hard-coded one.
    """
    if not url:
        return
    try:
        if IS_WINDOWS:
            os.startfile(url)                      # noqa: S606 - shell handler intended
        elif sys.platform == "darwin":
            subprocess.Popen(["open", url])
        else:
            subprocess.Popen(["xdg-open", url])
    except OSError:
        pass


def open_in_file_manager(path: Path) -> None:
    """Reveal *path* in Explorer/Finder/Nautilus."""
    path = Path(path)
    try:
        if IS_WINDOWS:
            subprocess.Popen(["explorer", "/select,", str(path)])
        elif sys.platform == "darwin":
            subprocess.Popen(["open", "-R", str(path)])
        else:
            subprocess.Popen(["xdg-open", str(path.parent)])
    except OSError:
        pass
