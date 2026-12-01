"""The Flet front-end: a HUD-styled control panel.

Layout
------
::

    ┌──────────────────────────────────────────────────────────────┐
    │ DRCOM · JLU          ▓ keepalive / heading tape ▓     12:00  │  header
    ├──────────────────────────────────────────────────────────────┤
    │ [状态] [日志] [账号] [设置] [关于]                             │  nav
    ├──────────────────────────────────────────────────────────────┤
    │  ┌────────────────────────────────────────────────────────┐  │
    │  │   HUD canvas: FPV · pitch ladder · tapes · corners     │  │
    │  └────────────────────────────────────────────────────────┘  │
    │   状态      IP            在线时长        账号                 │  hero readouts
    │  [登录] [注销] [重连] [端口诊断]                               │  actions
    │   今日 / 本周 / 掉线 / 延迟 / 丢包 / 流量                      │  stats
    └──────────────────────────────────────────────────────────────┘

Threading
---------
The controller publishes from worker threads, so the listener only pushes onto
a :class:`queue.Queue`.  A single ``asyncio`` task (``_ui_tick``) drains that
queue and mutates widgets — all Flet access stays on the UI event loop.
"""

from __future__ import annotations

import asyncio
import inspect
import os
import queue
import sys
import threading
import time
from pathlib import Path

import flet as ft

from ..config import CLOSE_ACTION_LABELS, CLOSE_ACTIONS, DEFAULT_PROBE_TARGETS
from ..controller import AppController, ControllerEvent
from ..engine import EngineState
from ..logbus import LogRecordView
from ..traffic import format_bytes
from .hud import HudTelemetry, HudPainter
from .theme import HUD, hud_of
from .tray import TrayIcon, tray_available
from flet import canvas as cv

__all__ = ["DrcomApp", "run_gui"]

VIEWS = ("状态", "日志", "账号", "设置", "关于")

STATE_LABELS = {
    EngineState.IDLE: "待机",
    EngineState.BINDING: "绑定端口",
    EngineState.CHALLENGING: "获取挑战码",
    EngineState.AUTHENTICATING: "认证中",
    EngineState.ONLINE: "在线",
    EngineState.RETRY_WAIT: "等待重试",
    EngineState.FATAL: "需处理",
    EngineState.STOPPED: "已停止",
}


class DrcomApp:
    """Builds and drives the UI.  One instance per Flet page."""

    #: Hard ceiling on shutdown.  If the client never acknowledges the window
    #: destroy we exit anyway, so a wedged client cannot keep the process --
    #: and port 61440 -- alive.
    quit_watchdog_seconds: float = 4.0

    def __init__(
        self,
        controller: AppController,
        *,
        minimized: bool = False,
        enable_tray: bool = True,
        on_before_exit: Callable[[], None] | None = None,
    ) -> None:
        self.controller = controller
        self.minimized = minimized
        self.enable_tray = enable_tray
        self._on_before_exit = on_before_exit
        self._before_exit_done = False
        #: Set once shutdown has finished, so the quit watchdog can stand down.
        self._exit_now = threading.Event()

        self.page: ft.Page | None = None
        self.hud = self._make_hud()
        self.events: "queue.Queue[ControllerEvent]" = queue.Queue(maxsize=256)
        self.log_queue: "queue.Queue[LogRecordView]" = queue.Queue(maxsize=1024)

        #: Set by the tray thread when the user asks for the window back after
        #: it was released.  A plain Event rather than the UI queue: with no
        #: client attached nothing drains that queue, so a queued request would
        #: never be seen.
        self._show_requested = threading.Event()
        #: Set by the tray thread when "quit" is picked and no window is up.
        self._quit_requested = threading.Event()
        #: True once a window was released and a fresh one should be built.
        self.relaunch_wanted = False

        self.active_view = VIEWS[0]
        self._tray: TrayIcon | None = None
        self._view_proc = None
        self._view_pid_file: str | None = None
        self._last_keepalive_at = 0.0
        self._telemetry = HudTelemetry()
        self._canvas_size = (820.0, 360.0)
        self._log_rows: list[ft.Control] = []
        self._log_paused = False
        self._pending_log_count = 0
        self._selfcheck_running = False
        self._last_tooltip = ""
        self._last_status_snapshot = ""
        self._last_dashboard_key: tuple | None = None
        self._ui_dirty = True
        self._sweep_task = None

        # Exponential moving averages for the instrument feeds.  Raw readings
        # are far too jittery to point an instrument at: a needle that twitches
        # every sample is harder to read than one that lags by a second.
        self._ema: dict[str, float] = {}
        self._ema_alpha = 0.25
        # Signature of the last painted frame, so an unchanged HUD is not
        # rebuilt (rebuilding 280 shapes every second also caused visible churn).
        self._hud_signature: tuple | None = None
        self._hud_painter: HudPainter | None = None
        self._hud_painter_key: tuple | None = None
        #: Real client-area size, as reported by ``page.on_resize``.  This is
        #: the only trustworthy source: ``page.window.width`` echoes back the
        #: value we assigned, which is how the canvas ended up wider than its
        #: container and got clipped on the right.
        self._page_size: tuple[float, float] = (0.0, 0.0)
        #: Canvas height, decided once at build time (never from a resize event).
        self._canvas_height = 380.0

        # widget refs created in build()
        self.hero_status: ft.Text | None = None
        self.hero_ip: ft.Text | None = None
        self.hero_uptime: ft.Text | None = None
        self.hero_account: ft.Text | None = None
        self.state_pill: ft.Container | None = None
        self.state_pill_text: ft.Text | None = None
        self.clock_text: ft.Text | None = None
        self.phase_bar: ft.ProgressBar | None = None
        self.message_text: ft.Text | None = None
        self.advice_text: ft.Text | None = None
        self.alert_panel: ft.Container | None = None
        self.stat_cells: dict[str, ft.Text] = {}
        self.log_list: ft.ListView | None = None
        self.log_file_text: ft.Text | None = None
        self.nav_buttons: dict[str, ft.Container] = {}
        self.view_host: ft.Container | None = None
        self.decor_canvas: cv.Canvas | None = None
        self.sweep_canvas: cv.Canvas | None = None
        self.instrument_canvas: cv.Canvas | None = None
        self.canvas_host: ft.Container | None = None
        self.sweep_band: ft.Container | None = None
        self.update_banner: ft.Container | None = None
        self.update_banner_text: ft.Text | None = None
        self.update_status_text: ft.Text | None = None

    @staticmethod
    def _enqueue_bounded(q: queue.Queue, item) -> None:
        while True:
            try:
                q.put_nowait(item)
                return
            except queue.Full:
                try:
                    q.get_nowait()
                except queue.Empty:
                    return

    # ------------------------------------------------------------------
    # token / style helpers
    # ------------------------------------------------------------------
    def _make_hud(self) -> HUD:
        ui = self.controller.config.ui
        return hud_of(
            high_contrast=ui.high_contrast,
            reduce_motion=ui.reduce_motion,
            decorations=ui.hud_decorations,
            scanline_animation=ui.scanline_animation,
        )

    @property
    def palette(self):
        return self.hud.palette

    def _glow(self, color: str, blur: float = 8.0):
        return self.hud.glow_shadow(color, blur)

    def _text(
        self,
        value: str,
        *,
        color: str | None = None,
        size: int | None = None,
        mono: bool = False,
        weight=None,
        glow: float | None = None,
        selectable: bool = False,
        text_align=None,
        expand: bool | None = None,
    ) -> ft.Text:
        color = color or self.palette.text
        style = ft.TextStyle(
            color=color,
            size=size or self.hud.size_body,
            font_family=self.hud.font_mono if mono else (self.hud.font_ui or None),
            shadow=self._glow(color, glow) if glow else None,
        )
        return ft.Text(
            value,
            style=style,
            weight=weight,
            selectable=selectable,
            text_align=text_align,
            expand=expand,
        )

    def _button(
        self,
        label: str,
        on_click,
        *,
        accent: str | None = None,
        icon: str | None = None,
        primary: bool = False,
        tooltip: str | None = None,
    ) -> ft.Control:
        accent = accent or self.palette.cyan
        style = ft.ButtonStyle(
            color=self.palette.bg if primary else accent,
            bgcolor=accent if primary else "transparent",
            overlay_color=self.palette.panel_alt,
            side=ft.BorderSide(1, accent),
            shape=ft.RoundedRectangleBorder(radius=self.hud.radius),
            padding=ft.Padding.symmetric(horizontal=18, vertical=12),
            text_style=ft.TextStyle(
                size=self.hud.size_body,
                font_family=self.hud.font_mono,
                color=self.palette.bg if primary else accent,
            ),
        )
        return ft.Button(
            content=self._text(label, color=self.palette.bg if primary else accent, mono=True),
            icon=icon,
            icon_color=self.palette.bg if primary else accent,
            style=style,
            on_click=on_click,
            tooltip=tooltip,
            height=42,
        )

    def _panel(
        self,
        content: ft.Control,
        *,
        title: str | None = None,
        accent: str | None = None,
        padding: int | None = None,
        expand: bool | None = None,
        height: int | None = None,
    ) -> ft.Container:
        """A HUD card: opaque surface, hairline border, corner accent."""
        accent = accent or self.palette.cyan
        blocks: list[ft.Control] = []
        if title:
            blocks.append(
                ft.Row(
                    [
                        ft.Container(width=3, height=13, bgcolor=accent),
                        self._text(title, color=accent, size=self.hud.size_label,
                                   mono=True, weight=ft.FontWeight.W_600),
                    ],
                    spacing=8,
                )
            )
        blocks.append(content)
        return ft.Container(
            content=ft.Column(blocks, spacing=self.hud.gap, tight=True),
            bgcolor=self.palette.panel,
            border=ft.Border.all(1, self.palette.border),
            border_radius=self.hud.radius,
            padding=padding if padding is not None else self.hud.pad,
            expand=expand,
            height=height,
        )

    # ------------------------------------------------------------------
    # entry point
    # ------------------------------------------------------------------
    async def main(self, page: ft.Page) -> None:
        self.page = page
        cfg = self.controller.config

        page.title = "JLU DrCOM NG · 吉林大学校园网认证"
        page.bgcolor = self.palette.bg
        page.padding = 0
        page.spacing = 0
        page.theme_mode = ft.ThemeMode.DARK
        page.theme = ft.Theme(font_family=self.hud.font_ui or None)

        # -- window ------------------------------------------------------
        try:
            # Arm the close intercept first.  The native window appears as soon
            # as the client connects, well before this method finishes building
            # the shell, so installing it at the end left a window (seconds
            # long) where the X button would really close the app.
            page.window.prevent_close = True
            page.window.on_event = self._on_window_event
        except Exception:
            pass
        try:
            page.window.width = max(1000, int(cfg.ui.window_width))
            page.window.height = max(700, int(cfg.ui.window_height))
            page.window.min_width = 900
            page.window.min_height = 660
            page.window.bgcolor = self.palette.bg
            # Spec 3.4: keep window opacity at 1 — the HUD look comes from the
            # opaque base + translucent decoration layer, not from fading the
            # whole window (which would fade the text too).
            page.window.opacity = 1.0
        except Exception:
            pass

        page.add(self._build_shell())
        try:
            page.update()
        except Exception:
            pass

        # Remove before adding: this method runs again for every rebuilt window,
        # and a duplicated listener would deliver every event twice.
        self.controller.remove_listener(self._on_controller_event)
        self.controller.add_listener(self._on_controller_event)
        self.controller.log.remove_listener(self._on_log_record)
        self.controller.log.add_listener(self._on_log_record)

        # Seed the log panel with whatever is already buffered.
        for record in self.controller.log.snapshot()[-200:]:
            self._enqueue_bounded(self.log_queue, record)

        try:
            page.on_resize = lambda event: page.run_task(self._on_page_resize, event)
        except Exception:
            pass

        page.run_task(self._ui_tick)
        page.run_task(self._clock_tick)
        if self.hud.scanline_animation:
            self._sweep_task = page.run_task(self._sweep_tick)
        self._sync_update_banner()

        if self.enable_tray:
            self._setup_tray()

        if self._quit_requested.is_set():
            self._quit()
            return
        if self._show_requested.is_set():
            self._show_requested.clear()
            self.minimized = False

        # Hiding the window and authenticating are independent decisions.  They
        # used to share an if/elif, so launching minimised -- which is exactly
        # what the autostart entry does ("--autostart --minimized") -- took the
        # hide branch and never reached the login branch: auto-login silently
        # did nothing at boot, and start_background() was skipped too, leaving
        # a tray icon with no ticker and no session.
        if self.minimized and (cfg.ui.start_minimized or cfg.ui.minimize_to_tray):
            self._hide_window()

        # Idempotent, and normally already done by the entry point before this
        # window existed -- see AppController.begin_session.
        self.controller.begin_session()

        try:
            # Re-assert the intercept: the window may have been hidden at
            # launch, and a client reconnect can drop window state.
            page.window.prevent_close = True
            page.window.on_event = self._on_window_event
        except Exception:
            pass

    # ------------------------------------------------------------------
    # shell
    # ------------------------------------------------------------------
    def _build_update_banner(self) -> ft.Container:
        self.update_banner_text = self._text(
            "", color=self.palette.cyan, size=self.hud.size_body, mono=True, expand=True
        )
        self.update_banner = ft.Container(
            content=ft.Row(
                [
                    ft.Icon(ft.Icons.SYSTEM_UPDATE_ALT, color=self.palette.cyan, size=18),
                    self.update_banner_text,
                    self._button(
                        "查看更新",
                        lambda e: self._open_available_update(),
                        primary=True,
                        accent=self.palette.cyan,
                    ),
                    self._button(
                        "跳过此版本",
                        lambda e: self._skip_available_update(),
                        accent=self.palette.text_muted,
                    ),
                ],
                spacing=10,
                vertical_alignment=ft.CrossAxisAlignment.CENTER,
            ),
            bgcolor=self.palette.panel_alt,
            border=ft.Border.all(1, self.palette.cyan),
            border_radius=self.hud.radius,
            padding=ft.Padding.symmetric(horizontal=12, vertical=8),
            margin=ft.Margin.only(left=self.hud.pad, right=self.hud.pad, bottom=6),
            visible=False,
        )
        return self.update_banner

    def _sync_update_banner(self) -> None:
        banner = getattr(self, "update_banner", None)
        label = getattr(self, "update_banner_text", None)
        if banner is None or label is None:
            return
        info = getattr(self.controller, "available_update", None)
        if info is None or info.version == self.controller.config.update.skipped_version:
            banner.visible = False
            label.value = ""
        else:
            label.value = f"发现新版本 v{info.version}（当前 v{self.controller.version}）"
            banner.visible = True
        self._ui_dirty = True

    def _build_shell(self) -> ft.Control:
        self.view_host = None
        return ft.Column(
            [
                self._build_header(),
                self._build_nav(),
                self._build_update_banner(),
                ft.Container(
                    content=self._build_view(self.active_view),
                    expand=True,
                    padding=ft.Padding.only(left=self.hud.pad, right=self.hud.pad, bottom=self.hud.pad),
                ),
            ],
            spacing=0,
            expand=True,
        )

    def _build_header(self) -> ft.Control:
        self.state_pill_text = self._text("待机", color=self.palette.offline, size=self.hud.size_label, mono=True)
        self.state_pill = ft.Container(
            content=ft.Row(
                [
                    ft.Container(width=8, height=8, border_radius=4, bgcolor=self.palette.offline,
                                 key="pill_dot"),
                    self.state_pill_text,
                ],
                spacing=7,
                tight=True,
            ),
            bgcolor=self.palette.panel_alt,
            border=ft.Border.all(1, self.palette.border),
            border_radius=3,
            padding=ft.Padding.symmetric(horizontal=12, vertical=6),
        )

        self.clock_text = self._text("--:--:--", color=self.palette.text_dim, size=self.hud.size_body, mono=True)
        self.phase_bar = ft.ProgressBar(
            value=0.0,
            width=120,
            height=4,
            color=self.palette.green,
            bgcolor=self.palette.panel_alt,
        )

        return ft.Container(
            content=ft.Row(
                [
                    ft.Container(width=4, height=26, bgcolor=self.palette.green),
                    self._text(
                        "JLU · DRCOM NG",
                        color=self.palette.green,
                        size=self.hud.size_title + 3,
                        mono=True,
                        weight=ft.FontWeight.W_700,
                        glow=10,
                    ),
                    self._text("校园网认证", color=self.palette.text_muted, size=self.hud.size_label),
                    self.state_pill,
                    ft.Container(expand=True),
                    ft.Column(
                        [
                            self._text("保活周期", color=self.palette.text_muted, size=self.hud.size_micro, mono=True),
                            self.phase_bar,
                        ],
                        spacing=3,
                        tight=True,
                    ),
                    self.clock_text,
                ],
                spacing=14,
                vertical_alignment=ft.CrossAxisAlignment.CENTER,
            ),
            bgcolor=self.palette.panel,
            padding=ft.Padding.symmetric(horizontal=self.hud.pad, vertical=12),
            border=ft.Border.only(bottom=ft.BorderSide(1, self.palette.border)),
        )

    def _build_nav(self) -> ft.Control:
        items = []
        for name in VIEWS:
            button = ft.Container(
                content=self._text(name, color=self.palette.text_muted, size=self.hud.size_body),
                padding=ft.Padding.symmetric(horizontal=16, vertical=9),
                border_radius=self.hud.radius,
                on_click=lambda e, n=name: self._switch_view(n),
                ink=True,
            )
            self.nav_buttons[name] = button
            items.append(button)
        self._paint_nav()
        return ft.Container(
            content=ft.Row(items, spacing=6),
            padding=ft.Padding.only(left=self.hud.pad, right=self.hud.pad, top=8, bottom=4),
        )

    def _paint_nav(self) -> None:
        for name, button in self.nav_buttons.items():
            active = name == self.active_view
            button.bgcolor = self.palette.cyan_wash if active else None
            button.border = ft.Border.only(bottom=ft.BorderSide(2, self.palette.cyan)) if active else None
            text = button.content
            if isinstance(text, ft.Text):
                text.style.color = self.palette.cyan if active else self.palette.text_muted
                text.style.shadow = self._glow(self.palette.cyan, 6) if (active and self.hud.glow) else None

    def _switch_view(self, name: str, *, force: bool = False) -> None:
        if (not force and name == self.active_view) or self.view_host is None:
            return
        self.active_view = name
        self._paint_nav()
        self.view_host.content = self._build_view(name)
        if name == "状态":
            self._hud_signature = None
            self._last_dashboard_key = None
            self._refresh_dashboard()
        self._ui_dirty = True
        self._safe_update()

    def _build_view(self, name: str) -> ft.Control:
        builder = {
            "状态": self._view_dashboard,
            "日志": self._view_logs,
            "账号": self._view_account,
            "设置": self._view_settings,
            "关于": self._view_about,
        }[name]
        control = builder()
        if self.view_host is None:
            self.view_host = ft.Container(content=control, expand=True)
            return self.view_host
        return control

    # ------------------------------------------------------------------
    # view: 状态 (the HUD dashboard)
    # ------------------------------------------------------------------
    def _view_dashboard(self) -> ft.Control:
        # Choose the HUD height once.  Deriving it from a resize event would make
        # the container height depend on its own measurement.
        self._canvas_height = self._initial_canvas_height()
        self._canvas_size = (self._canvas_size[0], self._canvas_height)

        # --- HUD canvas stack ------------------------------------------
        self.decor_canvas = self._make_decor_canvas()
        self.instrument_canvas = cv.Canvas(shapes=[], width=self._canvas_size[0], height=self._canvas_size[1])
        # Positioned children (left/top set) do not contribute to the Stack's
        # size in Flutter, so the Stack fills its container and the canvases can
        # never push it wider than the available space.
        self.decor_canvas.left = 0
        self.decor_canvas.top = 0
        self.instrument_canvas.left = 0
        self.instrument_canvas.top = 0
        stack_controls: list[ft.Control] = [self.decor_canvas, self.instrument_canvas]
        # The sweeping band only exists when motion is allowed (spec 3.4 rule 5).
        self.sweep_band = None
        if self.hud.scanline_animation:
            self.sweep_band = ft.Container(
                width=self._canvas_size[0],
                height=2,
                bgcolor=self.palette.glow_soft,
                top=-10,
                left=0,
            )  # left/top set -> positioned, so it does not size the Stack
            stack_controls.append(self.sweep_band)

        self.canvas_host = ft.Container(
            content=ft.Stack(stack_controls, expand=True),
            bgcolor=self.palette.panel_sunk,
            border=ft.Border.all(1, self.palette.border),
            border_radius=self.hud.radius,
            clip_behavior=ft.ClipBehavior.HARD_EDGE,
            expand=True,
            height=int(self._canvas_size[1]),
        )

        # --- hero readouts ---------------------------------------------
        self.hero_status = self._text("离线", color=self.palette.offline, size=self.hud.size_hero,
                                      mono=True, weight=ft.FontWeight.W_700, glow=14)
        self.hero_ip = self._text("—", color=self.palette.text, size=22, mono=True, selectable=True)
        self.hero_uptime = self._text("00:00:00", color=self.palette.cyan, size=22, mono=True)
        self.hero_account = self._text("(未设置)", color=self.palette.text_dim, size=16, mono=True)

        hero = ft.Container(
            content=ft.ResponsiveRow(
                [
                    ft.Container(self._readout_block("状态", self.hero_status), col={"sm": 6, "md": 3}),
                    ft.Container(self._readout_block("本机 IP", self.hero_ip), col={"sm": 6, "md": 3}),
                    ft.Container(self._readout_block("在线时长", self.hero_uptime), col={"sm": 6, "md": 3}),
                    ft.Container(self._readout_block("账号", self.hero_account), col={"sm": 6, "md": 3}),
                ],
                run_spacing=self.hud.gap,
                spacing=self.hud.gap,
            ),
            bgcolor=self.palette.panel,
            border=ft.Border.all(1, self.palette.border),
            border_radius=self.hud.radius,
            padding=self.hud.pad,
        )

        # --- message / advice banner -----------------------------------
        self.message_text = self._text("尚未开始认证。", color=self.palette.text_dim, size=self.hud.size_body)
        self.advice_text = self._text("", color=self.palette.amber, size=self.hud.size_body)
        self.alert_panel = ft.Container(
            content=ft.Column(
                [self.message_text, self.advice_text],
                spacing=6,
                tight=True,
            ),
            bgcolor=self.palette.panel_alt,
            border=ft.Border.only(left=ft.BorderSide(3, self.palette.cyan)),
            padding=ft.Padding.symmetric(horizontal=14, vertical=10),
            border_radius=self.hud.radius,
            visible=False,
        )

        # --- actions ----------------------------------------------------
        actions = ft.Row(
            [
                self._button("登录", self._on_login, primary=True, accent=self.palette.green, icon=ft.Icons.POWER_SETTINGS_NEW),
                self._button("注销", self._on_logout, accent=self.palette.amber, icon=ft.Icons.LOGOUT),
                self._button("重新连接", self._on_reconnect, accent=self.palette.cyan, icon=ft.Icons.REFRESH),
                self._button("端口诊断", self._on_diagnose, accent=self.palette.violet, icon=ft.Icons.MEDICAL_SERVICES),
                self._button("导出日志", self._on_export_logs, accent=self.palette.text_dim, icon=ft.Icons.SAVE_ALT),
            ],
            spacing=10,
            wrap=True,
        )

        # --- stats grid --------------------------------------------------
        stats = ft.ResponsiveRow(
            [
                ft.Container(self._stat_cell("today", "今日在线"), col={"sm": 4, "md": 2}),
                ft.Container(self._stat_cell("week", "本周在线"), col={"sm": 4, "md": 2}),
                ft.Container(self._stat_cell("drops", "掉线次数"), col={"sm": 4, "md": 2}),
                ft.Container(self._stat_cell("rtt", "延迟"), col={"sm": 4, "md": 2}),
                ft.Container(self._stat_cell("loss", "丢包"), col={"sm": 4, "md": 2}),
                ft.Container(self._stat_cell("traffic", "本次流量"), col={"sm": 4, "md": 2}),
            ],
            run_spacing=self.hud.gap,
            spacing=self.hud.gap,
        )

        return ft.Column(
            [
                self.canvas_host,
                hero,
                self.alert_panel,
                actions,
                stats,
            ],
            spacing=self.hud.gap,
            expand=True,
        )

    def _initial_canvas_height(self) -> float:
        """A one-time HUD height based on the window we asked for.

        The HUD adapts to whatever height it is handed -- its corner readouts
        and mode bar are all positioned from the bottom edge.  So the only way
        to get this wrong is to ask for more than the surrounding layout will
        show, which is what used to happen: a 780 px window leaves about 327 px
        for the canvas while the old ratio asked for 406 px, so the bottom
        79 px -- both lower readout blocks and the mode bar -- were clipped away
        and could not be seen at the default window size.
        """
        try:
            window_height = float(getattr(self.page.window, "height", 0) or 0)
        except (TypeError, ValueError):
            window_height = 0.0
        if window_height <= 0:
            window_height = 780.0
        # Still computed from the window size we asked for, and still fixed for
        # the session: deriving it from a measurement of the container is what
        # would turn this into a measure/relayout loop.
        return min(
            self.HUD_MAX_HEIGHT,
            max(self.HUD_MIN_HEIGHT, window_height - self.HUD_CHROME_HEIGHT),
        )

    def _make_decor_canvas(self) -> cv.Canvas:
        """Static decoration layer, drawn once per resize."""
        width, height = self._canvas_size
        painter = HudPainter(self.hud, width=width, height=height)
        painter.shapes = []
        painter.grid()
        painter.scanlines(phase=0.0)
        painter.frame_marks()
        return cv.Canvas(shapes=painter.shapes, width=width, height=height)

    def _readout_block(self, label: str, value: ft.Text) -> ft.Control:
        return ft.Column(
            [
                self._text(label, color=self.palette.text_muted, size=self.hud.size_label, mono=True),
                value,
            ],
            spacing=3,
            tight=True,
        )

    def _stat_cell(self, key: str, label: str) -> ft.Control:
        value = self._text("—", color=self.palette.text, size=15, mono=True)
        self.stat_cells[key] = value
        return ft.Column(
            [
                self._text(label, color=self.palette.text_muted, size=self.hud.size_micro, mono=True),
                value,
            ],
            spacing=2,
            tight=True,
        )

    # ------------------------------------------------------------------
    # view: 日志
    # ------------------------------------------------------------------
    def _view_logs(self) -> ft.Control:
        self._log_rows = [self._log_row(r) for r in self.controller.log.snapshot()[-400:]]
        self.log_list = ft.ListView(
            controls=list(self._log_rows),
            spacing=1,
            padding=8,
            auto_scroll=True,
            expand=True,
        )
        self.log_file_text = self._text(
            f"日志文件：{self.controller.log.file_path}",
            color=self.palette.text_muted,
            size=self.hud.size_micro,
            mono=True,
            selectable=True,
        )

        def toggle_pause(_event) -> None:
            self._log_paused = not self._log_paused
            self._flash("日志已暂停刷新" if self._log_paused else "日志已恢复刷新", True)

        def toggle_hex(_event) -> None:
            self.controller.log.protocol_hex = not self.controller.log.protocol_hex
            self.controller.config.logging.protocol_hex = self.controller.log.protocol_hex
            self.controller.store.save()
            state = "开" if self.controller.log.protocol_hex else "关"
            # In native mode the datagrams are sent and received by drcomd.exe,
            # which read its settings once at startup.  Flipping this side only
            # changed a flag nobody was watching -- the switch did nothing at
            # all.  Tell the daemon to re-read config.json; /reload applies only
            # the diagnostics switches, so a live session is not disturbed.
            reloader = getattr(self.controller.engine, "reload_config", None)
            if callable(reloader):
                ok = reloader()
                if ok:
                    self._flash(f"协议十六进制转储：{state}", True)
                else:
                    self._flash(f"协议十六进制转储：{state}（原生核心未响应，重启客户端后生效）", False)
            else:
                self._flash(f"协议十六进制转储：{state}", True)

        controls = ft.Row(
            [
                self._button("暂停/继续", toggle_pause, accent=self.palette.amber),
                self._button("协议转储开关", toggle_hex, accent=self.palette.cyan),
                self._button("导出日志", self._on_export_logs, accent=self.palette.green),
                self._button("打开日志目录", self._on_open_log_dir, accent=self.palette.violet),
            ],
            spacing=10,
            wrap=True,
        )

        note = self._text(
            "账号在写入日志前已脱敏（形如 20****26）；密码从不写入日志。",
            color=self.palette.text_muted,
            size=self.hud.size_micro,
        )

        return ft.Column(
            [
                controls,
                ft.Container(
                    content=self.log_list,
                    bgcolor=self.palette.panel_sunk,
                    border=ft.Border.all(1, self.palette.border),
                    border_radius=self.hud.radius,
                    expand=True,
                ),
                self.log_file_text,
                note,
            ],
            spacing=self.hud.gap,
            expand=True,
        )

    def _log_row(self, record: LogRecordView) -> ft.Control:
        color = {
            "ERROR": self.palette.danger,
            "CRITICAL": self.palette.danger,
            "WARNING": self.palette.amber,
            "PACKET": self.palette.text_muted,
            "INFO": self.palette.text_dim,
        }.get(record.level, self.palette.text_dim)
        if record.is_packet:
            color = self.palette.violet
        return ft.Row(
            [
                self._text(record.clock, color=self.palette.text_muted, size=self.hud.size_micro, mono=True),
                self._text(f"{record.level:<7}", color=color, size=self.hud.size_micro, mono=True),
                self._text(record.message, color=color, size=self.hud.size_micro, mono=True,
                           selectable=True, expand=True),
            ],
            spacing=8,
            tight=True,
        )

    # ------------------------------------------------------------------
    # view: 账号
    # ------------------------------------------------------------------
    def _view_account(self) -> ft.Control:
        from ..config import Account

        controller = self.controller
        account = controller.config.active_account()

        account_field = self._field("学号 / 账号", account.account if account else "",
                                    hint="例如 2023xxxxxxxx")
        mac_field = self._field("网卡 MAC", account.mac if account else "",
                                hint="AA:BB:CC:DD:EE:FF")
        # 这一条别的客户端从来不说，害得很多人以为必须填「本机真实 MAC」，
        # 其实服务器只拿这串去比对开户时登记的那一个。
        mac_note = self._text(
            "填什么都行，只要和开网时登记的那一个一致就能认证过；"
            "建议填自己物理网卡（有线或无线）的地址，别用虚拟网卡的。",
            color=self.palette.text_dim,
            size=self.hud.size_micro,
        )
        label_field = self._field("备注名（可选）", account.label if account else "", hint="例如 宿舍以太网")
        password_field = self._field("密码", "", hint="留空表示不修改", password=True)

        auto_switch = ft.Switch(
            label="开机后自动登录此账号",
            value=bool(account.auto_login) if account else False,
            active_color=self.palette.green,
        )

        def detect_mac(_event) -> None:
            from ..netiface import pick_relevant_interface

            # pick_relevant_interface is keyword-only on purpose; passing these
            # positionally raised TypeError on every click of this button.
            iface = pick_relevant_interface(
                server=controller.config.auth.server, port=controller.config.auth.port
            )
            if iface and iface.mac:
                mac_field.value = iface.mac
                mac_field.update()
                self._flash(f"已填入 {iface.label} 的 MAC：{iface.mac}（本地地址可能是虚拟网卡，请核对）", True)
            else:
                self._flash("没有自动识别到网卡，请手动填写", False)

        def save(_event) -> None:
            target = controller.config.active_account()
            if target is None:
                target = Account()
                controller.store.add_account(target, make_active=True)
            target.account = (account_field.value or "").strip()
            target.mac = (mac_field.value or "").strip().upper()
            target.label = (label_field.value or "").strip()
            target.auto_login = bool(auto_switch.value)

            if not target.account:
                self._flash("账号不能为空", False)
                return
            try:
                from ..protocol import mac_to_bytes

                if target.mac:
                    mac_to_bytes(target.mac)
            except ValueError as exc:
                self._flash(str(exc), False)
                return

            notes = []
            if password_field.value:
                _ok, message = controller.save_password(password_field.value)
                notes.append(message)
                password_field.value = ""
            if controller.engine and controller.engine.is_running:
                ok_apply, apply_msg = controller.apply_auth_settings(reconnect_if_needed=True)
                notes.append(apply_msg if ok_apply else f"配置已保存，但热更新失败：{apply_msg}")
            else:
                controller.store.save()
                notes.append("配置已保存")
            self._flash("；".join(notes), True)
            self._refresh_credentials_note()
            self._switch_view("账号", force=True)

        def test_bind(_event) -> None:
            self._on_diagnose(None)

        self.credential_note = self._text("", color=self.palette.text_muted, size=self.hud.size_micro)

        body = ft.Column(
            [
                self._panel(
                    ft.Column(
                        [
                            self._text(
                                "凭据保存在本机配置中，密码在 Windows 使用 DPAPI、在 Linux/macOS 使用 Fernet 加密，"
                                "配置文件里看不到明文。",
                                color=self.palette.text_dim,
                                size=self.hud.size_body,
                            ),
                            account_field,
                            mac_field,
                            mac_note,
                            label_field,
                            password_field,
                            auto_switch,
                            self.credential_note,
                            ft.Row(
                                [
                                    self._button("保存", save, primary=True, accent=self.palette.green,
                                                 icon=ft.Icons.SAVE),
                                    self._button("自动识别 MAC", detect_mac, accent=self.palette.cyan,
                                                 icon=ft.Icons.SEARCH),
                                    self._button("测试端口占用", test_bind, accent=self.palette.violet),
                                ],
                                spacing=10,
                                wrap=True,
                            ),
                        ],
                        spacing=self.hud.gap,
                    ),
                    title="账号与网卡",
                ),
                self._accounts_panel(),
            ],
            spacing=self.hud.gap,
            scroll=ft.ScrollMode.AUTO,
            expand=True,
        )
        self._refresh_credentials_note()
        return body

    def _accounts_panel(self) -> ft.Control:
        controller = self.controller
        rows: list[ft.Control] = []
        for account in controller.config.accounts:
            active = account.id == controller.config.active_account_id
            rows.append(
                ft.Container(
                    content=ft.Row(
                        [
                            ft.Container(
                                width=8, height=8, border_radius=4,
                                bgcolor=self.palette.green if active else self.palette.border,
                            ),
                            self._text(account.display_name, color=self.palette.text, size=self.hud.size_body),
                            self._text(account.mac or "(无 MAC)", color=self.palette.text_muted,
                                       size=self.hud.size_micro, mono=True),
                            self._text(("已存密码" if account.has_password() else "无密码"),
                                       color=self.palette.text_muted, size=self.hud.size_micro),
                            ft.Container(expand=True),
                            self._button("切换", lambda e, a=account: self._activate_account(a),
                                         accent=self.palette.cyan),
                            self._button("删除", lambda e, a=account: self._delete_account(a),
                                         accent=self.palette.danger),
                        ],
                        spacing=12,
                        vertical_alignment=ft.CrossAxisAlignment.CENTER,
                    ),
                    bgcolor=self.palette.panel_alt if active else None,
                    border=ft.Border.all(1, self.palette.border),
                    border_radius=self.hud.radius,
                    padding=10,
                )
            )

        def add(_event) -> None:
            from ..config import Account

            new = Account(label=f"账号 {len(controller.config.accounts) + 1}")
            controller.store.add_account(new, make_active=True)
            controller.store.save()
            self._switch_view("账号", force=True)
            self._flash("已新增账号，请填写信息", True)

        return self._panel(
            ft.Column(
                rows or [self._text("暂无账号。", color=self.palette.text_muted)],
                spacing=8,
            ),
            title=f"账号列表（{len(controller.config.accounts)}）",
        )

    def _field(self, label: str, value: str, *, hint: str = "", password: bool = False) -> ft.TextField:
        return ft.TextField(
            label=label,
            value=value,
            hint_text=hint,
            password=password,
            can_reveal_password=password,
            dense=True,
            bgcolor=self.palette.panel_sunk,
            border_color=self.palette.border,
            focused_border_color=self.palette.cyan,
            color=self.palette.text,
            cursor_color=self.palette.cyan,
            label_style=ft.TextStyle(color=self.palette.text_muted, size=self.hud.size_label),
            text_style=ft.TextStyle(color=self.palette.text, size=self.hud.size_body, font_family=self.hud.font_mono),
            border_radius=self.hud.radius,
        )

    def _refresh_credentials_note(self) -> None:
        note = getattr(self, "credential_note", None)
        if note is None:
            return
        account = self.controller.config.active_account()
        if account is None:
            note.value = ""
            return
        backend = self.controller.store.password_backend_note(account.id)
        masked = self.controller.masked_credentials()
        note.value = (
            f"当前账号 {masked['account']} · {masked['mac']} · "
            f"密码存储：{backend or ('未设置' if not account.has_password() else 'DPAPI')}"
        )

    def _activate_account(self, account) -> None:
        self.controller.config.active_account_id = account.id
        if self.controller.engine and self.controller.engine.is_running:
            ok, msg = self.controller.apply_auth_settings(reconnect_if_needed=True)
            self._switch_view("账号", force=True)
            self._flash(f"已切换到 {account.display_name}（{msg}）", ok)
        else:
            self.controller.store.save()
            self._switch_view("账号", force=True)
            self._flash(f"已切换到 {account.display_name}", True)

    def _delete_account(self, account) -> None:
        if len(self.controller.config.accounts) <= 1:
            self._flash("至少保留一个账号", False)
            return
        self.controller.config.accounts = [
            a for a in self.controller.config.accounts if a.id != account.id
        ]
        if self.controller.config.active_account_id == account.id:
            self.controller.config.active_account_id = self.controller.config.accounts[0].id
        self.controller.store.clear_password_cache()
        self.controller.store.save()
        self._switch_view("账号", force=True)
        self._flash(f"已删除 {account.display_name}", True)

    # ------------------------------------------------------------------
    # view: 设置
    # ------------------------------------------------------------------
    def _view_settings(self) -> ft.Control:
        cfg = self.controller.config
        controller = self.controller

        def make_switch(label: str, value: bool, *, on_change=None, disabled: bool = False) -> ft.Switch:
            control = ft.Switch(
                label=label,
                value=value,
                active_color=self.palette.green,
                on_change=on_change,
                disabled=disabled,
            )
            return control

        def persist(_event=None) -> None:
            controller.store.save()

        # --- reconnect ---------------------------------------------------
        reconnect_enabled = make_switch(
            "掉线后自动重连",
            cfg.reconnect.enabled,
            on_change=lambda e: (
                setattr(cfg.reconnect, "enabled", e.control.value),
                controller.apply_reconnect_settings(),
            ),
        )
        min_delay = self._field("最小重试间隔（秒）", str(cfg.reconnect.min_delay))
        max_delay = self._field("最大重试间隔（秒）", str(cfg.reconnect.max_delay))
        quiet_enabled = make_switch(
            "启用夜间静默（重连间隔放宽）",
            cfg.reconnect.quiet_hours_enabled,
            on_change=lambda e: (
                setattr(cfg.reconnect, "quiet_hours_enabled", e.control.value),
                controller.apply_reconnect_settings(),
            ),
        )
        quiet_start = self._field("静默开始（HH:MM）", cfg.reconnect.quiet_hours_start)
        quiet_end = self._field("静默结束（HH:MM）", cfg.reconnect.quiet_hours_end)

        def save_reconnect(_event) -> None:
            try:
                cfg.reconnect.min_delay = max(1.0, float(min_delay.value or 5))
                cfg.reconnect.max_delay = max(cfg.reconnect.min_delay, float(max_delay.value or 300))
            except ValueError:
                self._flash("重试间隔必须是数字", False)
                return
            cfg.reconnect.quiet_hours_start = quiet_start.value or "01:00"
            cfg.reconnect.quiet_hours_end = quiet_end.value or "06:00"
            ok, msg = controller.apply_reconnect_settings()
            self._flash(msg, ok)

        # --- startup ------------------------------------------------------
        has_tray = self._tray is not None or self._native_tray_active() or tray_available()
        autostart = make_switch(
            "开机自动启动" + ("" if has_tray else "（当前环境无系统托盘）"),
            controller.autostart_enabled(),
            on_change=lambda e: self._on_autostart(e.control.value),
        )
        close_action_note = self._text(
            "", color=self.palette.text_muted, size=self.hud.size_micro
        )
        close_action = ft.SegmentedButton(
            segments=[
                ft.Segment(value="ask", label=ft.Text("每次询问")),
                ft.Segment(value="tray", label=ft.Text("最小化到托盘")),
                ft.Segment(value="quit", label=ft.Text("直接退出")),
            ],
            # NB: a *list*, not a set.  Flet 1.0 annotates `selected` as
            # list[str]; handing it a set makes msgpack raise
            # "TypeError: can not serialize 'set' object" when the patch is
            # sent, and because _safe_update swallows that, the whole view
            # silently failed to render -- the settings tab looked dead.
            selected=[cfg.ui.close_action if cfg.ui.close_action in CLOSE_ACTIONS else "ask"],
            allow_empty_selection=False,
            allow_multiple_selection=False,
            # Keep the tick: with three short labels the coloured underline
            # alone is easy to miss, and this is a setting the user has to be
            # able to read at a glance.
            show_selected_icon=True,
            selected_icon=ft.Icon(ft.Icons.CHECK, color=self.palette.green, size=16),
            style=ft.ButtonStyle(
                color=self.palette.text,                 # 17.7:1 on panel_sunk
                bgcolor=self.palette.panel_sunk,
                side=ft.BorderSide(1, self.palette.border),
            ),
            on_change=lambda e: self._on_close_action_change(e),
        )
        # Stored so the chooser can refresh it after "记住我的选择".
        self.close_action_control = close_action
        self.close_action_note = close_action_note
        self._sync_close_action_control()
        auto_login_launch = make_switch("启动后自动登录", cfg.ui.auto_login_on_launch,
                                        on_change=lambda e: (setattr(cfg.ui, "auto_login_on_launch", e.control.value), persist()))
        # Keep the memory claim honest: 100-190 MB is what flet.exe actually
        # holds on this machine, and the parenthetical is the price (a rebuild).
        # With the native core this switch has nothing left to control -- the
        # window process always exits on close -- so it is shown as locked
        # rather than removed, which would look like a missing feature.
        native_tray = self._native_tray_active()
        release_ui = make_switch(
            "关闭窗口时释放界面内存（原生核心模式下界面进程整体退出）"
            if native_tray
            else "关闭窗口时释放界面内存（约 100–190 MB，重新打开约需 1 秒）",
            cfg.ui.release_ui_on_close or native_tray,
            on_change=lambda e: (setattr(cfg.ui, "release_ui_on_close", e.control.value), persist()),
            disabled=native_tray or not has_tray,
        )

        # --- HUD / accessibility -------------------------------------------
        reduce_motion = make_switch("减少动态效果（关闭扫描线扫过动画）", cfg.ui.reduce_motion,
                                    on_change=lambda e: self._set_ui_flag("reduce_motion", e.control.value))
        high_contrast = make_switch("高对比度模式（关闭发光、加亮文字）", cfg.ui.high_contrast,
                                    on_change=lambda e: self._set_ui_flag("high_contrast", e.control.value))
        decorations = make_switch("显示 HUD 装饰层（网格 / 扫描线）", cfg.ui.hud_decorations,
                                  on_change=lambda e: self._set_ui_flag("hud_decorations", e.control.value))
        scanline = make_switch("扫描线扫过动画（默认关，开了会更耗电）", cfg.ui.scanline_animation,
                               on_change=lambda e: self._set_ui_flag("scanline_animation", e.control.value),
                               disabled=cfg.ui.reduce_motion)

        contrast_note = self._text(
            "所有正文颜色与背景的对比度均已实测 ≥ 4.5:1（WCAG AA）。"
            "本程序不降低窗口整体不透明度——HUD 质感来自不透明深色底 + 半透明装饰层，"
            "这样文字不会被桌面内容冲淡。",
            color=self.palette.text_muted,
            size=self.hud.size_micro,
        )

        # --- notifications -------------------------------------------------
        notify_desktop = make_switch("桌面通知", cfg.notify.desktop,
                                     on_change=lambda e: (setattr(cfg.notify, "desktop", e.control.value), persist()))
        webhook = self._field("Webhook URL（可选）", cfg.notify.webhook, hint="POST JSON 到该地址")
        hook_command = self._field("外部命令（可选）", cfg.notify.command,
                                   hint='例如 notify.bat "{event}"')

        def save_notify(_event) -> None:
            cfg.notify.webhook = (webhook.value or "").strip()
            cfg.notify.command = (hook_command.value or "").strip()
            persist()
            self._flash("通知设置已保存", True)

        # --- local API -------------------------------------------------------
        api_enabled = make_switch("启用本地状态接口（HTTP）", cfg.api.enabled,
                                  on_change=lambda e: self._toggle_api(e.control.value))
        api_port = self._field("接口端口", str(cfg.api.port))
        status_file = make_switch("同时写状态文件", cfg.api.status_file,
                                  on_change=lambda e: (setattr(cfg.api, "status_file", e.control.value),
                                                       setattr(controller.status_writer, "enabled", e.control.value),
                                                       persist()))
        api_note = self._text(
            chr(10).join([
                "GET /status /health /metrics /stats /logs /diag 开放读取。",
                "POST /login /logout /reconnect /probe 需要 X-DrCOM-Token 头"
                "（否则你浏览的网页可以跨站调用本机接口）。",
                f"令牌写在 {controller.data_dir / 'api-token.txt'}，「关于」页也会显示。",
                f"状态文件：{controller.status_writer.path}",
            ]),
            color=self.palette.text_muted,
            size=self.hud.size_micro,
            selectable=True,
        )

        def save_api(_event) -> None:
            try:
                port = int(api_port.value or 8848)
                if not (1 <= port <= 65535):
                    raise ValueError
                cfg.api.port = port
            except ValueError:
                self._flash("端口必须是 1–65535 的数字", False)
                return
            ok, msg = controller.apply_api_settings()
            self._flash(msg, ok)

        # --- probe / traffic --------------------------------------------------
        def toggle_probe(value: bool) -> None:
            cfg.probe.enabled = bool(value)
            ok, msg = controller.apply_probe_settings()
            self._flash(msg, ok)

        probe_enabled = make_switch("启用网络质量探测（延迟 / 丢包）", cfg.probe.enabled,
                                    on_change=lambda e: toggle_probe(e.control.value))
        probe_targets = self._field("探测目标（逗号分隔）", ", ".join(cfg.probe.targets))
        traffic_enabled = make_switch("启用流量统计", cfg.traffic.enabled,
                                      on_change=lambda e: (setattr(cfg.traffic, "enabled", e.control.value), persist()))

        def save_probe(_event) -> None:
            targets = [t.strip() for t in (probe_targets.value or "").split(",") if t.strip()]
            cfg.probe.targets = targets or list(DEFAULT_PROBE_TARGETS)
            ok, msg = controller.apply_probe_settings()
            self._flash(msg, ok)

        # --- advanced protocol ---------------------------------------------
        from ..remote_engine import daemon_path

        core_bin = "drcomd.exe" if sys.platform == "win32" else "drcomd"
        native_present = daemon_path() is not None

        def toggle_native_core(value: bool) -> None:
            cfg.auth.native_core = bool(value)
            ok, msg = controller.apply_auth_settings(
                reconnect_if_needed=bool(controller.engine and controller.engine.is_running)
            )
            self._sync_close_action_control()
            self._flash(msg, ok)

        native_core = make_switch(
            f"使用原生认证核心（{core_bin}，常驻约 1 MB）",
            cfg.auth.native_core,
            on_change=lambda e: toggle_native_core(e.control.value),
            disabled=not native_present,
        )
        native_note = self._text(
            (f"开着：认证跑在独立的 {core_bin} 里，重新打开窗口会无缝接回原会话，不中断在线；"
             "切换或修改协议参数后立即热更新生效。")
            if native_present else
            f"找不到 {core_bin}，只能用内置的 Python 认证核心（功能一样，只是常驻内存高一些）。",
            color=self.palette.text_dim,
            size=self.hud.size_micro,
        )

        alt_port = make_switch(
            "允许备选源端口自愈（61440 被占用时改用邻近端口）",
            cfg.auth.allow_alternate_port,
            on_change=lambda e: (
                setattr(cfg.auth, "allow_alternate_port", e.control.value),
                controller.apply_auth_settings(reconnect_if_needed=False),
            ),
        )
        server_field = self._field("认证服务器", cfg.auth.server)
        port_field = self._field("认证端口", str(cfg.auth.port))
        timeout_field = self._field("收包超时（毫秒）", str(cfg.auth.timeout_ms))
        keepalive_field = self._field("保活间隔（秒）", str(int(cfg.auth.keepalive_interval)))

        # 绑定地址留空 = 自动挑网卡；填具体 IP 则固定用它。
        bind_field = self._field(
            "本地绑定地址（留空＝自动）",
            cfg.auth.bind_address,
            hint="留空自动选择；填 0.0.0.0 也等同于自动",
        )
        bind_note = self._text(
            "留空＝自动：交给系统选路，单网卡（只插网线或只连 WiFi）时最省事。"
            "填成具体 IP＝固定用该网卡，例如有线 172.18.x.x、无线 10.67.x.x。",
            color=self.palette.text_muted,
            size=self.hud.size_micro,
        )
        iface_fallback = make_switch(
            "收不到回应时改用本机各网卡地址重试（多网卡/VPN 抢路由时才需要）",
            cfg.auth.auto_interface_fallback,
            on_change=lambda e: (
                setattr(cfg.auth, "auto_interface_fallback", e.control.value),
                controller.apply_auth_settings(reconnect_if_needed=False),
            ),
        )

        def detect_bindable(_event) -> None:
            """List the addresses the engine would try right now."""
            from ..netiface import candidate_bind_addresses

            found = candidate_bind_addresses(server=cfg.auth.server, port=cfg.auth.port)
            if found:
                self._flash(f"自动模式会试：0.0.0.0 → " + " → ".join(found), True)
            else:
                self._flash("没找到可用的本机地址，请检查网卡是否已连接", False)

        def save_protocol(_event) -> None:
            raw_bind = (bind_field.value or "").strip()
            # "自动" 与 "0.0.0.0" 是同一个意思，统一存空串，配置里一眼能看懂。
            cfg.auth.bind_address = "" if raw_bind in ("0.0.0.0", "::", "*") else raw_bind
            cfg.auth.server = (server_field.value or "").strip() or "10.100.61.3"
            try:
                cfg.auth.port = int(port_field.value or 61440)
                cfg.auth.bind_port = cfg.auth.port
                cfg.auth.timeout_ms = int(timeout_field.value or 3000)
                cfg.auth.keepalive_interval = max(5.0, float(keepalive_field.value or 20))
            except ValueError:
                self._flash("端口/超时必须为数字", False)
                return
            ok, msg = controller.apply_auth_settings(
                reconnect_if_needed=bool(controller.engine and controller.engine.is_running)
            )
            self._flash(msg, ok)

        # --- auto-update ---------------------------------------------------
        update_auto = make_switch(
            "联网后自动检查更新（GitHub Releases，仅在校园网认证上线后请求）",
            cfg.update.auto_check,
            on_change=lambda e: (setattr(cfg.update, "auto_check", e.control.value), persist()),
        )
        update_mirror = self._field(
            "下载加速镜像前缀（可选，仅限 https://，留空直连 GitHub）",
            cfg.update.mirror_prefix,
            hint="例如 https://ghproxy.net",
        )

        def save_update(_event) -> None:
            prefix = (update_mirror.value or "").strip()
            if prefix and not prefix.lower().startswith("https://"):
                self._flash("镜像前缀必须以 https:// 开头", False)
                return
            cfg.update.mirror_prefix = prefix
            persist()
            self._flash("自动更新设置已保存", True)

        return ft.Column(
            [
                self._panel(ft.Column([reconnect_enabled, ft.Row([min_delay, max_delay], spacing=10),
                                       quiet_enabled, ft.Row([quiet_start, quiet_end], spacing=10),
                                       self._button("保存重连策略", save_reconnect, accent=self.palette.cyan)],
                                      spacing=self.hud.gap), title="重连与节流"),
                self._panel(
                    ft.Column(
                        [
                            autostart,
                            auto_login_launch,
                            self._text("点击窗口右上角关闭按钮时：", color=self.palette.text_dim,
                                       size=self.hud.size_body),
                            close_action,
                            close_action_note,
                            release_ui,
                        ],
                        spacing=6,
                    ),
                    title="启动与窗口",
                ),
                self._panel(ft.Column([reduce_motion, high_contrast, decorations, scanline, contrast_note],
                                      spacing=4), title="界面与无障碍"),
                self._panel(ft.Column([notify_desktop, webhook, hook_command,
                                       self._button("保存通知设置", save_notify, accent=self.palette.cyan)],
                                      spacing=self.hud.gap), title="通知"),
                self._panel(ft.Column([api_enabled, api_port, status_file, api_note,
                                       self._button("保存接口设置", save_api, accent=self.palette.cyan)],
                                      spacing=self.hud.gap), title="本地状态接口"),
                self._panel(ft.Column([probe_enabled, probe_targets, traffic_enabled,
                                       self._button("保存探测设置", save_probe, accent=self.palette.cyan)],
                                      spacing=self.hud.gap), title="探测与流量"),
                self._panel(
                    ft.Column(
                        [
                            update_auto,
                            update_mirror,
                            self._button("保存更新设置", save_update, accent=self.palette.cyan),
                        ],
                        spacing=self.hud.gap,
                    ),
                    title="自动更新",
                ),
                self._panel(ft.Column([server_field, ft.Row([port_field, timeout_field, keepalive_field], spacing=10),
                                       bind_field,
                                       bind_note,
                                       iface_fallback,
                                       ft.Row([self._button("保存协议参数", save_protocol, accent=self.palette.amber),
                                               self._button("查看本机可选地址", detect_bindable, accent=self.palette.cyan,
                                                            icon=ft.Icons.SEARCH)], spacing=10, wrap=True),
                                       alt_port,
                                       native_core,
                                       native_note],
                                      spacing=self.hud.gap), title="协议参数（高级）"),
            ],
            spacing=self.hud.gap,
            scroll=ft.ScrollMode.AUTO,
            expand=True,
        )

    # ------------------------------------------------------------------
    # view: 关于
    # ------------------------------------------------------------------
    def _view_about(self) -> ft.Control:
        controller = self.controller
        from .. import __version__

        def open_dir(_event) -> None:
            from ..single_instance import open_in_file_manager

            open_in_file_manager(controller.data_dir)

        lines = [
            ("版本", __version__),
            ("许可证", "AGPL-3.0（源码公开，网络服务同样受约束）"),
            ("项目主页", "https://github.com/hZsFN/jlu-drcom-ng"),
            ("认证服务器", f"{controller.config.auth.server}:{controller.config.auth.port}"),
            ("本地绑定端口", str(controller.config.auth.bind_port)),
            ("数据目录", str(controller.data_dir)),
            ("日志文件", str(controller.log.file_path or "")),
            ("状态文件", str(controller.status_writer.path)),
        ]
        if controller.config.api.enabled:
            lines.append(
                ("控制令牌", controller.api.control_token if controller.api.is_running
                 else "（接口未运行）")
            )
        rows = [
            ft.Row(
                [
                    self._text(f"{key}", color=self.palette.text_muted, size=self.hud.size_label, mono=True, expand=2),
                    self._text(str(value), color=self.palette.text, size=self.hud.size_body, mono=True,
                               selectable=True, expand=5),
                ],
                spacing=10,
            )
            for key, value in lines
        ]

        notes = [
            "协议实现按「挑战 → 登录 → keepalive1 → keepalive2」四段报文循环工作，"
            "报文构造已与可用实现的真实抓包逐字节比对一致。",
            "注销说明：本变体的 Dr.COM 没有客户端注销报文，「注销」等于停止保活并关闭套接字，"
            "服务端在超时后释放会话。",
            "密码在 Windows 使用 DPAPI（绑定当前系统账号）加密、在 Linux/macOS 使用 Fernet 加密后以 Base64 存储；"
            "两者均不可用时才降级为可逆混淆并在界面明确告警。",
            "账号写入日志前会脱敏，密码任何时候都不写日志。",
            "本程序以 AGPL-3.0 分发：原版客户端实现按 GPL-3.0 发布，依 GPLv3 第 13 条与 "
            "AGPLv3 的组合条款，整体改用 AGPL-3.0；用它对外提供网络服务时，修改后的源码同样要公开。",
        ]

        self.update_status_text = self._text(
            f"发现新版本 v{controller.available_update.version}"
            if controller.available_update
            else "点击「检查更新」向 GitHub Releases 查询最新版本。",
            color=self.palette.cyan if controller.available_update else self.palette.text_muted,
            size=self.hud.size_micro,
            mono=True,
        )

        return ft.Column(
            [
                self._panel(ft.Column(rows, spacing=8), title="运行环境"),
                self._panel(
                    ft.Column([self._text(n, color=self.palette.text_dim, size=self.hud.size_body, selectable=True)
                               for n in notes], spacing=8),
                    title="实现说明",
                ),
                ft.Row(
                    [
                        self._button("检查更新", self._on_check_updates, accent=self.palette.cyan,
                                     icon=ft.Icons.SYSTEM_UPDATE_ALT),
                        self._button("打开数据目录", open_dir, accent=self.palette.cyan, icon=ft.Icons.FOLDER_OPEN),
                        self._button("导出日志", self._on_export_logs, accent=self.palette.green),
                        self._button("端口诊断", self._on_diagnose, accent=self.palette.violet),
                    ],
                    spacing=10,
                    wrap=True,
                ),
                self.update_status_text,
                self._panel(
                    ft.Column(
                        [
                            self._text(
                                "连不上、卡在获取挑战码、报端口被占——先跑一次自检，"
                                "它会把账号、端口、路由、核心、自启、权限逐项查一遍；"
                                "需要管理员权限的项目会明确标为「跳过」，不会假装通过。",
                                color=self.palette.text_dim, size=self.hud.size_body,
                            ),
                            ft.Row(
                                [
                                    self._button("常见错误检测", self._on_selfcheck,
                                                 accent=self.palette.amber, icon=ft.Icons.TROUBLESHOOT),
                                    self._button("排障指南", self._on_open_guide,
                                                 accent=self.palette.cyan, icon=ft.Icons.MENU_BOOK),
                                    self._button("在线文档", self._on_open_guide_online,
                                                 accent=self.palette.violet, icon=ft.Icons.PUBLIC),
                                ],
                                spacing=10,
                                wrap=True,
                            ),
                        ],
                        spacing=10,
                    ),
                    title="遇到问题",
                ),
            ],
            spacing=self.hud.gap,
            scroll=ft.ScrollMode.AUTO,
            expand=True,
        )

    # ------------------------------------------------------------------
    # actions
    # ------------------------------------------------------------------
    def _on_login(self, _event) -> None:
        ok, message = self.controller.request_login()
        self._flash(message, ok)

    def _on_logout(self, _event) -> None:
        ok, message = self.controller.request_logout()
        self._flash(message, ok)

    def _on_reconnect(self, _event) -> None:
        ok, message = self.controller.request_reconnect()
        self._flash(message, ok)

    def _on_diagnose(self, _event) -> None:
        data = self.controller.diagnostics()
        port = data["bind_port"]
        if data["bind_free"]:
            self._show_dialog("端口诊断", f"端口 {port} 当前可用，可以直接登录。")
            return
        from ..binding import diagnose_bind_error

        diagnosis = diagnose_bind_error(port, data["bind_error_code"])
        self._show_dialog(diagnosis.headline, diagnosis.to_text())

    def _on_export_logs(self, _event) -> None:
        path = self.controller.export_logs()
        self._flash(f"日志已导出到 {path}", True)

    # -- troubleshooting entry points ------------------------------------
    def _on_selfcheck(self, _event) -> None:
        """Run every cheap check off the UI thread.

        The probes shell out (netsh, Get-NetRoute) and a route query on a slow
        machine takes seconds; doing that on the Flet thread freezes the window
        and looks like a crash, which is the one impression a diagnostic tool
        must never give.
        """
        if self._selfcheck_running:
            return
        self._selfcheck_running = True
        self._flash("正在检测…（约需数秒）", True)
        threading.Thread(target=self._selfcheck_worker, name="selfcheck", daemon=True).start()

    def _selfcheck_worker(self) -> None:
        from ..selfcheck import run_self_check

        text = ""
        try:
            report = run_self_check(self.controller)
            text = report.to_text()
        except Exception as exc:
            self.controller.log.error("常见错误检测失败：%r", exc)
            text = f"检测未能完成：{exc!r}\n请导出日志反馈。"
        finally:
            self._selfcheck_running = False
        if self.page is None:
            return
        try:
            self.page.run_task(self._show_selfcheck, text)
        except Exception:
            pass

    async def _show_selfcheck(self, text: str) -> None:
        self._show_dialog("常见错误检测", text)

    def _on_open_guide(self, _event) -> None:
        """Show the guide inside the app.

        A machine that cannot authenticate usually has no working network, so
        the shipped copy has to render here rather than be handed to a browser.
        """
        from ..helpdocs import GUIDE_URL, read_guide
        from ..single_instance import open_url

        text = read_guide()
        if not text:
            self._show_dialog(
                "排障指南",
                "没有找到随包安装的 docs/troubleshooting.md。\n"
                "可以用下面的「在线文档」在浏览器里打开，或从项目主页查看。\n"
                f"{GUIDE_URL}",
            )
            return
        if self.page is None:
            return
        try:
            body = ft.Markdown(
                text,
                selectable=True,
                extension_set=ft.MarkdownExtensionSet.GITHUB_FLAVORED,
                code_theme=ft.MarkdownCodeTheme.A11Y_DARK,
            )
        except Exception:
            body = ft.Column(
                [self._text(line, color=self.palette.text_dim, size=self.hud.size_body, selectable=True)
                 for line in text.splitlines()],
                spacing=2,
                scroll=ft.ScrollMode.AUTO,
            )
        dialog = ft.AlertDialog(
            modal=False,
            title=self._text("常见故障排障指南", color=self.palette.cyan, size=self.hud.size_title, mono=True),
            content=ft.Container(
                content=ft.Column([body], scroll=ft.ScrollMode.AUTO, expand=True),
                width=820,
                height=600,
            ),
            bgcolor=self.palette.panel,
            actions=[
                self._button("在线文档", lambda e: open_url(GUIDE_URL), accent=self.palette.violet),
                self._button("知道了", lambda e: self._close_dialog(), accent=self.palette.cyan),
            ],
        )
        self.page.show_dialog(dialog)

    def _on_open_guide_online(self, _event) -> None:
        from ..helpdocs import GUIDE_URL
        from ..single_instance import open_url

        open_url(GUIDE_URL)
        self._flash("已在浏览器中打开在线文档", True)

    def _on_open_log_dir(self, _event) -> None:
        from ..single_instance import open_in_file_manager

        target = self.controller.log.file_path or self.controller.data_dir
        open_in_file_manager(Path(target))

    def _on_autostart(self, enabled: bool) -> None:
        ok, message = self.controller.set_autostart(enabled)
        self._flash(message, ok)

    def _toggle_api(self, enabled: bool) -> None:
        self.controller.config.api.enabled = bool(enabled)
        ok, message = self.controller.apply_api_settings()
        self._flash(message, ok)

    def _close_action_from_event(self, event) -> str:
        """Read the chosen value out of a SegmentedButton event.

        ``selected`` is a list in Flet 1.0, and the value may also arrive on the
        event itself, so accept every shape rather than trusting one.
        """
        control = getattr(event, "control", None)
        selected = getattr(control, "selected", None)
        if selected is None:
            value = getattr(event, "data", None) or getattr(event, "value", None)
            if isinstance(value, str):
                return value
            selected = value
        if isinstance(selected, str):
            return selected
        if selected:
            return next(iter(selected))
        return ""

    def _on_close_action_change(self, event) -> None:
        action = self._close_action_from_event(event)
        if action not in CLOSE_ACTIONS:
            return
        self.controller.config.ui.close_action = action
        self.controller.store.save()
        self._sync_close_action_control()
        self._flash(f"关闭窗口时：{CLOSE_ACTION_LABELS[action]}", True)

    def _sync_close_action_control(self) -> None:
        """Keep the settings selector and its hint in step with the config."""
        control = getattr(self, "close_action_control", None)
        if control is None:
            return
        action = self.controller.config.ui.close_action
        try:
            control.selected = [action]
        except Exception:
            pass
        note = getattr(self, "close_action_note", None)
        if note is not None:
            if action == "ask":
                note.value = "每次点关闭都会询问，并可选「记住我的选择」。"
            elif action == "tray":
                if self._native_tray_active():
                    note.value = (
                        "关闭即整个界面进程退出（只留约 1 MB 的原生核心），"
                        "认证不断；点托盘图标可重新打开窗口。"
                    )
                elif self._tray is not None or tray_available():
                    if self.controller.config.ui.release_ui_on_close:
                        note.value = (
                            "关闭即释放界面进程并退到托盘，可回收一百多 MB 内存；"
                            "认证继续在后台运行，点击托盘图标重新打开（约 1 秒）。"
                        )
                    else:
                        note.value = (
                            "关闭即隐藏到托盘，认证继续在后台运行；"
                            "要真正退出请用托盘菜单的「退出」，或在「设置」里改回。"
                        )
                elif self._native_core_active():
                    note.value = (
                        "当前桌面未检测到系统托盘，关闭即退出界面进程并由原生核心 drcomd "
                        "在后台继续认证；可从应用菜单重新打开窗口。"
                    )
                else:
                    note.value = (
                        "当前环境无可用系统托盘，关闭窗口将改为最小化到任务栏，认证不中断。"
                    )
            else:
                note.value = "关闭即退出程序，认证会中断。"
            note.color = self.palette.amber if action == "quit" else self.palette.text_muted
        self._safe_update()

    def _set_ui_flag(self, name: str, value: bool) -> None:
        setattr(self.controller.config.ui, name, value)
        self.controller.store.save()
        self.hud = self._make_hud()
        self._hud_signature = None
        self._hud_painter = None
        self._hud_painter_key = None
        if name == "high_contrast" and self.page is not None:
            try:
                self.page.bgcolor = self.palette.bg
                self.page.controls.clear()
                self.page.add(self._build_shell())
                self._sync_update_banner()
            except Exception:
                if self.view_host is not None:
                    self.view_host.content = self._build_view(self.active_view)
        elif self.view_host is not None:
            self.view_host.content = self._build_view(self.active_view)
        if name in ("scanline_animation", "reduce_motion") and self.page is not None:
            if self.hud.scanline_animation:
                if self._sweep_task is None or self._sweep_task.done():
                    self._sweep_task = self.page.run_task(self._sweep_tick)
            elif self._sweep_task is not None and not self._sweep_task.done():
                self._sweep_task.cancel()
                self._sweep_task = None
        self._ui_dirty = True
        self._safe_update()
        self._flash("界面设置已应用", True)

    # ------------------------------------------------------------------
    # auto-update UI
    # ------------------------------------------------------------------
    def _on_check_updates(self, _event) -> None:
        self._flash("正在向 GitHub Releases 检查更新…", True)
        if self.update_status_text is not None:
            self.update_status_text.value = "正在检查更新…"
            self._ui_dirty = True
            self._safe_update()
        self.controller.check_for_updates(manual=True, background=True)

    def _skip_available_update(self) -> None:
        info = getattr(self.controller, "available_update", None)
        if info is not None:
            self.controller.skip_update_version(info.version)
        self._sync_update_banner()
        self._safe_update()

    def _open_available_update(self) -> None:
        info = getattr(self.controller, "available_update", None)
        if info is not None:
            self._show_update_dialog(info)

    def _show_update_dialog(self, info) -> None:
        if self.page is None:
            return
        from .. import updater
        from ..single_instance import open_url

        install_kind = updater.detect_install_kind()
        asset = updater.select_asset(info, install_kind=install_kind)
        progress_bar = ft.ProgressBar(value=0.0, visible=False, color=self.palette.cyan, bgcolor=self.palette.panel_alt)
        progress_text = self._text("", color=self.palette.text_muted, size=self.hud.size_micro, mono=True)
        can_auto_install = bool(asset and asset.sha256 and install_kind != "source")

        asset_summary = (
            f"匹配安装包：{asset.name}（SHA-256: {asset.sha256[:16]}…）"
            if asset and asset.sha256
            else f"源码/手动更新模式（{install_kind}），可打开发布页手动获取。"
        )
        notes_text = (info.body or "无发布说明").strip()[:1600]

        def start_download(_event) -> None:
            if self.page is None:
                return
            progress_bar.visible = True
            progress_bar.value = None
            progress_text.value = "正在下载并校验 SHA-256…"
            self._safe_update()

            def _worker() -> None:
                def on_progress(prog) -> None:
                    frac = (
                        prog.downloaded_bytes / prog.total_bytes
                        if prog.total_bytes > 0
                        else None
                    )
                    if self.page is not None:
                        async def _upd() -> None:
                            progress_bar.value = frac
                            progress_text.value = prog.message
                            self._safe_update()
                        try:
                            self.page.run_task(_upd)
                        except Exception:
                            pass

                try:
                    res = self.controller.download_and_apply_update(info, progress_cb=on_progress)
                    if self.page is not None:
                        async def _done() -> None:
                            progress_bar.value = 1.0
                            progress_text.value = res.get("message", "更新已就绪")
                            self._safe_update()
                            if res.get("should_exit"):
                                await asyncio.sleep(0.4)
                                self._quit(deliberate=True)
                        self.page.run_task(_done)
                except Exception as exc:
                    if self.page is not None:
                        async def _err() -> None:
                            progress_bar.visible = False
                            progress_text.value = f"更新失败：{exc}"
                            progress_text.style.color = self.palette.amber
                            self._safe_update()
                        try:
                            self.page.run_task(_err)
                        except Exception:
                            pass

            threading.Thread(target=_worker, name="drcom-update-dl", daemon=True).start()

        actions = []
        if can_auto_install:
            actions.append(
                self._button("下载并安装", start_download, primary=True, accent=self.palette.green,
                             icon=ft.Icons.DOWNLOAD)
            )
        actions.extend([
            self._button("打开发布页", lambda e: open_url(info.html_url), accent=self.palette.cyan,
                         icon=ft.Icons.OPEN_IN_NEW),
            self._button("跳过此版本", lambda e: (self._skip_available_update(), self._close_dialog()),
                         accent=self.palette.text_muted),
            self._button("关闭", lambda e: self._close_dialog(), accent=self.palette.violet),
        ])

        dialog = ft.AlertDialog(
            modal=False,
            title=self._text(f"发现新版本 v{info.version}", color=self.palette.cyan,
                             size=self.hud.size_title, mono=True),
            content=ft.Container(
                content=ft.Column(
                    [
                        self._text(f"当前版本 v{self.controller.version} → 最新版本 v{info.version}",
                                   color=self.palette.text, size=self.hud.size_body, mono=True),
                        self._text(asset_summary, color=self.palette.text_muted, size=self.hud.size_micro, mono=True),
                        self._text(notes_text, color=self.palette.text_dim, size=self.hud.size_body, selectable=True),
                        progress_bar,
                        progress_text,
                    ],
                    spacing=8,
                    scroll=ft.ScrollMode.AUTO,
                ),
                width=560,
                height=340,
            ),
            bgcolor=self.palette.panel,
            actions=actions,
        )
        self.page.show_dialog(dialog)

    # ------------------------------------------------------------------
    # dialogs / flash
    # ------------------------------------------------------------------
    def _show_dialog(self, title: str, body: str, *, selectable: bool = True) -> None:
        if self.page is None:
            return
        dialog = ft.AlertDialog(
            modal=False,
            title=self._text(title, color=self.palette.cyan, size=self.hud.size_title, mono=True),
            content=ft.Container(
                content=ft.Column(
                    [
                        self._text(line, color=self.palette.text_dim, size=self.hud.size_body, selectable=selectable)
                        for line in body.splitlines() or [""]
                    ],
                    spacing=4,
                    scroll=ft.ScrollMode.AUTO,
                ),
                width=620,
                height=min(460, 40 + 22 * len(body.splitlines())),
            ),
            bgcolor=self.palette.panel,
            actions=[self._button("知道了", lambda e: self._close_dialog(), accent=self.palette.cyan)],
        )
        self.page.show_dialog(dialog)

    def _close_dialog(self) -> None:
        if self.page is not None:
            self.page.pop_dialog()

    def _flash(self, message: str, ok: bool = True) -> None:
        """Show a message in the dashboard banner and log it."""
        (self.controller.log.info if ok else self.controller.log.warning)("UI: %s", message)
        if self.message_text is None:
            return
        self.message_text.value = message
        self.message_text.style.color = self.palette.text_dim if ok else self.palette.amber
        self.message_text.style.shadow = self._glow(self.message_text.style.color, 6) if self.hud.glow else None
        if self.alert_panel is not None:
            self.alert_panel.visible = True
        self._safe_update()

    def _set_alert(self, message: str, advice: str = "", *, color: str | None = None) -> None:
        if self.message_text is None:
            return
        color = color or self.palette.text_dim
        self.message_text.value = message
        self.message_text.style.color = color
        self.advice_text.value = advice
        self.advice_text.style.color = self.palette.amber
        if self.alert_panel is not None:
            self.alert_panel.visible = True
            self.alert_panel.border = ft.Border.only(left=ft.BorderSide(3, color))
        self._ui_dirty = True

    # ------------------------------------------------------------------
    # tray / window
    # ------------------------------------------------------------------
    def _native_core_active(self) -> bool:
        """Is authentication delegated to drcomd?"""
        from ..remote_engine import RemoteEngine

        return isinstance(getattr(self.controller, "engine", None), RemoteEngine)

    def _native_tray_active(self) -> bool:
        """Whether the resident native daemon itself owns the tray icon (Win32)."""
        return (
            sys.platform == "win32"
            and self._native_core_active()
            and bool(getattr(self.controller, "enable_tray", True))
        )

    def _setup_tray(self) -> None:
        # Idempotent: a rebuilt window must reuse the icon started by the first
        # one, or the old icon would be orphaned (and quit twice).
        if self._tray is not None:
            return
        if self._native_tray_active():
            # Windows drcomd.exe owns the Win32 tray icon. On Linux, pystray
            # in this process still provides the desktop tray icon.
            return
        if not tray_available():
            if sys.platform == "linux":
                self.controller.log.warning(
                    "未检测到可用的 Linux 托盘后端（需要 dbus-fast 或 pystray）；"
                    "若使用原生核心 drcomd，关闭窗口仍可在后台保持认证。"
                )
            else:
                self.controller.log.warning(
                    "未安装 pystray，无法创建系统托盘图标；「关闭时隐藏」将改为最小化，"
                    "以免窗口无法找回。安装：pip install pystray"
                )
            return
        self._tray = TrayIcon(
            tooltip="JLU DrCOM NG · 待机",
            on_show=lambda: self._tray_show(),
            on_toggle=lambda: self._tray_engine("tray_toggle"),
            on_reconnect=lambda: self._tray_engine("tray_reconnect"),
            on_quit=lambda: self._tray_quit(),
        )
        if not self._tray.start():
            self._tray = None
            if sys.platform == "linux":
                self.controller.log.warning(
                    "当前桌面环境未提供系统托盘服务（GNOME 请启用 AppIndicator 扩展）；"
                    "关闭窗口后原生核心仍会在后台保持认证。"
                )
        else:
            backend = getattr(self._tray, "backend_name", "")
            if backend:
                self.controller.log.info("系统托盘图标已就绪（后端：%s）", backend)

    def _tray_engine(self, kind: str) -> None:
        """Tray login/logout or reconnect.

        With a window these travel through the UI queue so the banner updates.
        Without one the queue has no reader, so drive the controller directly --
        the engine never depended on the window.
        """
        if self.page is not None:
            self._enqueue_bounded(self.events, ControllerEvent(kind=kind))
            return
        try:
            if kind == "tray_toggle":
                if self.controller.online:
                    self.controller.request_logout()
                else:
                    self.controller.request_login()
            else:
                self.controller.request_reconnect()
        except Exception as exc:  # pragma: no cover - tray thread
            self.controller.log.warning(f"托盘命令失败：{exc!r}")

    def _tray_show(self) -> None:
        """Tray "show": bring the window up, rebuilding it if it was released.

        Runs on the pystray thread, so it must not touch Flet directly.  When a
        window exists the UI tick picks the event up; when none does, the Event
        wakes the ``run_gui`` loop, which starts a fresh client.
        """
        if self.page is not None:
            self._enqueue_bounded(self.events, ControllerEvent(kind="tray_show"))
            return
        self._show_requested.set()

    def _tray_quit(self) -> None:
        """Tray "quit", which may arrive while no window exists."""
        if self.page is not None:
            self._enqueue_bounded(self.events, ControllerEvent(kind="tray_quit"))
            return
        # Released window: there is no page to run the graceful path on, so
        # wake the run_gui loop and let it shut down from the main thread.
        self._quit_requested.set()
        self._show_requested.set()

    def _hide_window(self) -> None:
        """Close to the tray.

        Two ways, depending on ``ui.release_ui_on_close``:

        * release (default) -- destroy the Flet client.  It is a separate
          process holding 100-190 MB, and a hidden window never gives any of
          it back.  The engine and the tray keep running; the window is
          rebuilt on demand (about a second).
        * hide -- keep the client alive and just stop showing the window.

        Without a tray, native-core Linux can still close the window cleanly
        (``drcomd`` stays online and reattaches on next launch); Python-only
        mode minimises instead so the session is not lost.
        """
        if self.page is None:
            return
        if self._native_tray_active():
            # Nothing here outlives the window on Windows native mode.
            self._leave_ui_to_core()
            return
        if self._tray is None:
            if self._native_core_active():
                # Linux without a desktop tray host (e.g. stock GNOME): drcomd
                # still keeps the session alive after the UI process exits.
                self._leave_ui_to_core()
                return
            self._minimize()
            return
        if self.controller.config.ui.release_ui_on_close:
            self._release_window()
            return
        try:
            self.page.window.visible = False
            self.page.window.skip_task_bar = True
            self._safe_update()
            return
        except Exception:
            pass
        self._minimize()

    def _is_flet_view_alive(self) -> bool:
        proc = self._view_proc
        if proc is None:
            return False
        poll = getattr(proc, "poll", None)
        if callable(poll):
            try:
                return poll() is None
            except Exception:
                return False
        return getattr(proc, "returncode", None) is None

    def _terminate_flet_view(self) -> None:
        """Force-close a wedged Flet client process (notably on Linux GTK/Wayland)."""
        proc = self._view_proc
        pid_file = self._view_pid_file
        if proc is not None and self._is_flet_view_alive():
            try:
                proc.terminate()
            except Exception:
                pass
        if pid_file:
            try:
                from flet_desktop import close_flet_view

                close_flet_view(pid_file)
            except Exception:
                pass
        if proc is not None and self._is_flet_view_alive():
            try:
                proc.kill()
            except Exception:
                pass
        self._view_proc = None
        self._view_pid_file = None

    async def _teardown_window(self) -> None:
        """Disarm close interception, flush it, then destroy/close the client.

        On Linux GTK (``window_manager``), calling ``window.destroy()`` while
        ``prevent_close`` is still ``True`` (or before the ``prevent_close =
        False`` update has been flushed to the client) can leave the window
        stuck open.  Clearing and flushing ``prevent_close`` first, then
        falling back to ``window.close()`` and finally terminating a wedged
        Flet view process guarantees the window always closes cleanly.
        """
        page = self.page
        if page is None:
            return
        window = getattr(page, "window", None)
        had_real_view = self._is_flet_view_alive()
        if window is not None:
            try:
                window.prevent_close = False
            except Exception:
                pass
            try:
                window.on_event = None
            except Exception:
                pass
            self._safe_update()
            if had_real_view:
                await asyncio.sleep(0.05)

            try:
                await asyncio.wait_for(window.destroy(), timeout=1.5)
            except Exception as exc:
                # Destroy usually *succeeds and then* drops the session: the
                # client tears the window down, exits, and only then does the
                # awaiting call notice the socket is gone ("Session closed").
                self.controller.log.debug("销毁窗口时连接先断了：%r", exc)

            if had_real_view and self._is_flet_view_alive():
                for _ in range(5):
                    await asyncio.sleep(0.05)
                    if not self._is_flet_view_alive():
                        break
            if had_real_view and self._is_flet_view_alive():
                close_fn = getattr(window, "close", None)
                if callable(close_fn):
                    try:
                        await asyncio.wait_for(close_fn(), timeout=1.0)
                    except Exception:
                        pass
                for _ in range(7):
                    await asyncio.sleep(0.05)
                    if not self._is_flet_view_alive():
                        break
            if had_real_view and self._is_flet_view_alive():
                self.controller.log.debug("前端窗口未自行退出，强制结束 Flet 客户端进程。")
                self._terminate_flet_view()

    def _leave_ui_to_core(self) -> None:
        """Close the window by ending this process; drcomd keeps the session.

        This is the native-core variant of "close to tray".  There is no tray
        here any more (the daemon owns it on Windows, or no tray host exists on
        Linux) and no engine either, so keeping the process alive would buy
        nothing.  Instead the window closes, this process exits, and the core
        never stops authenticating.
        """
        # Stand the supervisor down.  It restarts a client that exited by
        # itself, so without this marker "close" would be undone five seconds
        # later, forever.  It never supervised the core, which is the part that
        # has to survive.
        try:
            self.controller.stats.checkpoint(force=True)
        except Exception:
            pass
        try:
            from ..watchdog import StopMarker

            StopMarker(self.controller.data_dir).write()
        except Exception:
            pass
        self.controller.log.info(
            "界面已关闭，认证由 drcomd 核心继续；重新打开客户端即可接回当前会话。"
        )
        self.relaunch_wanted = False
        self._run_before_exit()
        self._exit_now.clear()
        threading.Thread(
            target=self._force_exit_after,
            args=(self.quit_watchdog_seconds,),
            daemon=True,
        ).start()
        try:
            self.page.run_task(self._destroy_window_then_exit)
        except Exception:
            self._terminate_flet_view()
            self._finish_quit_now()

    async def _destroy_window_then_exit(self) -> None:
        """Close the client window first, then end the process."""
        try:
            await self._teardown_window()
        except Exception:
            pass
        self._finish_quit_now()

    def _release_window(self) -> None:
        """Destroy the Flet client, keeping the engine and the tray alive.

        ``ft.run`` returns once the client process is gone, which is what lets
        ``run_gui`` wait for the next "show" request instead of exiting.
        """
        if self.page is None:
            return
        self.relaunch_wanted = True
        self.controller.log.info("界面已释放，释放前端进程内存；认证继续在后台运行。")
        try:
            self.page.run_task(self._destroy_window)
        except Exception:
            self._minimize()

    async def _destroy_window(self) -> None:
        await self._teardown_window()

    def _minimize(self) -> None:
        if self.page is None:
            return
        try:
            self.page.window.minimized = True
            self._safe_update()
        except Exception:
            pass

    # -- window lifetime across releases --------------------------------
    def prepare_new_window(self) -> None:
        """Drop everything that belonged to the destroyed window.

        Controls are bound to the page (and the client process) that created
        them, so none of them may be carried into a rebuild.  The engine, the
        tray icon and the log buffer all survive: only the widgets go.
        """
        self.page = None
        self._log_rows = []
        self.log_list = None
        self.message_text = None
        self.advice_text = None
        self.alert_panel = None
        self.log_file_text = None
        self.close_action_control = None
        self.close_action_note = None
        self._hud_signature = None
        self._page_size = (0.0, 0.0)
        self._pending_log_count = 0
        self._log_paused = False
        # Events and log lines still queued belong to the old window; the log
        # bus itself is the source of truth on rebuild (main() re-seeds it).
        for pending in (self.events, self.log_queue):
            while True:
                try:
                    pending.get_nowait()
                except queue.Empty:
                    break
        # The user explicitly asked for the window back, so do not re-minimise.
        self.minimized = False

    def wait_for_show(self) -> bool:
        """Block until the tray asks for the window again.  False = quit."""
        while not self._quit_requested.is_set():
            if self._show_requested.wait(0.5):
                self._show_requested.clear()
                # "Quit" sets both events, because it also has to wake this
                # loop up.  Re-check on the way out, or an exit request would
                # be read as "open the window again".
                return not self._quit_requested.is_set()
        return False

    def _show_window(self) -> None:
        if self.page is None:
            return
        try:
            self.page.window.skip_task_bar = False
            self.page.window.visible = True
            self.page.window.minimized = False
            to_front = getattr(self.page.window, "to_front", None)
            if callable(to_front):
                if inspect.iscoroutinefunction(to_front):
                    self.page.run_task(to_front)
                else:
                    to_front()
            self._safe_update()
        except Exception:
            pass

    def _on_window_event(self, event) -> None:
        """Decide what the X button does.

        Note the mechanism: Flet delivers the event, but the window only stays
        open because ``page.window.prevent_close`` is set once at startup.
        Flet 1.0's ``WindowEvent`` is a plain object with no ``prevent_default``
        field, so setting that attribute on the event (as this used to) is
        silently ignored -- the window closed and the app exited no matter what
        the setting said.
        """
        try:
            close_event = getattr(ft.WindowEventType, "CLOSE", None)
            ev_type = getattr(event, "type", None)
            is_close = (
                (close_event is not None and ev_type == close_event)
                or str(getattr(ev_type, "value", ev_type)).lower() == "close"
            )
            if not is_close:
                return

            action = self.controller.config.ui.close_action
            if action == "tray":
                self._hide_window()
            elif action == "quit":
                self._quit()
            else:
                self._ask_close_action()
        except Exception as exc:  # pragma: no cover - never kill the app here
            self.controller.log.warning(f"处理关闭事件失败：{exc!r}")

    def _ask_close_action(self) -> None:
        """The first-time (and not-yet-remembered) chooser."""
        if self.page is None:
            return

        remember = ft.Checkbox(
            label="记住我的选择（之后不再询问，可在「设置」里改）",
            value=False,
            check_color=self.palette.panel,
            active_color=self.palette.green,
            label_style=ft.TextStyle(color=self.palette.text_dim, size=self.hud.size_body),
        )

        native_tray = self._native_tray_active()
        native_core = self._native_core_active()
        release = self.controller.config.ui.release_ui_on_close
        if native_tray:
            hint = (
                "关闭后整个界面进程退出，只留约 1 MB 的原生核心继续认证；"
                "点托盘图标可以重新打开窗口。"
            )
            primary_label = "关闭界面、继续认证"
        elif self._tray is not None:
            hint = (
                "关闭后界面进程会被释放（可回收一百多 MB 内存），认证继续在后台运行；"
                "点击托盘图标可以重新打开窗口。"
                if release
                else "隐藏到托盘后，认证继续在后台运行，点击托盘图标可以再打开。"
            )
            primary_label = "最小化到托盘"
        elif native_core:
            hint = (
                "当前桌面未检测到系统托盘（GNOME 请启用 AppIndicator 扩展）；"
                "关闭窗口后原生核心 drcomd 仍会在后台保持认证，可从应用菜单重新打开窗口。"
            )
            primary_label = "关闭界面、继续认证"
        else:
            hint = (
                "未检测到可用系统托盘（Linux 需 dbus-fast 或桌面托盘服务，其他环境需 pystray），"
                "将改为最小化到任务栏。"
                if sys.platform == "linux"
                else "未安装 pystray，无法隐藏到托盘，将改为最小化到任务栏。安装：pip install pystray"
            )
            primary_label = "最小化到托盘"

        def choose(action: str) -> None:
            if remember.value:
                cfg = self.controller.config
                cfg.ui.close_action = action
                self.controller.store.save()
                self._sync_close_action_control()
            self._close_dialog()
            if action == "tray":
                # Flash first: releasing the window throws the banner away.
                self._flash("已退到托盘，认证继续在后台运行", True)
                self._hide_window()
            else:
                self._quit()

        dialog = ft.AlertDialog(
            modal=True,
            title=self._text("关闭窗口", color=self.palette.cyan, size=self.hud.size_title, mono=True),
            content=ft.Container(
                content=ft.Column(
                    [
                        self._text(
                            "要让程序退到后台继续认证，还是彻底退出？",
                            color=self.palette.text, size=self.hud.size_body,
                        ),
                        self._text(hint, color=self.palette.text_muted, size=self.hud.size_micro),
                        remember,
                    ],
                    spacing=10,
                    tight=True,
                ),
                width=460,
            ),
            bgcolor=self.palette.panel,
            actions=[
                self._button(
                    primary_label,
                    lambda e: choose("tray"), primary=True,
                    accent=self.palette.green, icon=ft.Icons.MINIMIZE),
                self._button("退出程序", lambda e: choose("quit"), accent=self.palette.amber,
                             icon=ft.Icons.POWER_SETTINGS_NEW),
                self._button("取消", lambda e: self._close_dialog(), accent=self.palette.cyan),
            ],
        )
        self.page.show_dialog(dialog)

    # ------------------------------------------------------------------
    # async loops
    # ------------------------------------------------------------------
    async def _ui_tick(self) -> None:
        """Drain controller events and refresh only when state actually changes."""
        ticks = 0
        while True:
            await asyncio.sleep(0.5)
            try:
                events_handled = self._drain_events()
                logs_added = self._drain_logs()
                ticks += 1
                if events_handled or logs_added:
                    self._ui_dirty = True
                if ticks % 2 == 0:
                    if self.active_view == "状态":
                        self._refresh_dashboard()
                    elif self._tray is not None:
                        self._update_tooltip(self._build_telemetry())
                if self._ui_dirty:
                    self._ui_dirty = False
                    self._safe_update()
            except Exception as exc:  # pragma: no cover - never kill the loop
                self.controller.log.warning(f"界面刷新异常：{exc!r}")
                await asyncio.sleep(1.0)

    async def _clock_tick(self) -> None:
        while True:
            await asyncio.sleep(1.0)
            if self.clock_text is None or self.page is None:
                continue
            try:
                now_str = time.strftime("%H:%M:%S")
                if self.clock_text.value != now_str:
                    self.clock_text.value = now_str
                    self.clock_text.update()
                old_phase = self.phase_bar.value if self.phase_bar is not None else None
                self._update_phase()
                if self.phase_bar is not None and self.phase_bar.value != old_phase:
                    self.phase_bar.update()
            except Exception:
                pass

    async def _sweep_tick(self) -> None:
        """Animate the scanline band (opt-in; see UiConfig.scanline_animation)."""
        offset = 0
        while self.hud.scanline_animation:
            await asyncio.sleep(0.05)
            if self.sweep_band is None or self.page is None or self.active_view != "状态":
                continue
            offset = (offset + 3) % (int(self._canvas_size[1]) + 60)
            try:
                self.sweep_band.top = offset - 30
                self.sweep_band.update()
            except Exception:
                pass

    def _drain_events(self) -> int:
        count = 0
        while True:
            try:
                event = self.events.get_nowait()
            except queue.Empty:
                break
            self._handle_event(event)
            count += 1
        return count

    def _on_controller_event(self, event: ControllerEvent) -> None:
        # Called from worker threads — only enqueue.
        if self.page is None:
            if event.kind == "engine" and event.engine_event is not None:
                inner = event.engine_event
                if inner.kind == "core_gone":
                    payload = inner.payload or {}
                    if bool(payload.get("intentional")) or payload.get("exit_code") == 0:
                        self._quit()
                        return
            # Released window: nothing drains the queue, so the tray icon is the
            # only channel left.  Keep it truthful instead of letting events
            # pile up in a queue no one will ever read.
            self._notify_engine_headless(event)
            return
        self._enqueue_bounded(self.events, event)

    def _notify_engine_headless(self, event: ControllerEvent) -> None:
        """Tray balloon + tooltip while the window is closed."""
        if event.kind != "engine" or event.engine_event is None:
            return
        inner = event.engine_event
        if inner.kind == "online":
            self._notify_tray("已上线", f"IP {inner.ip}")
        elif inner.kind == "login_failed":
            self._notify_tray("认证失败", inner.message)
        elif inner.kind == "fatal":
            self._notify_tray("需要处理", inner.message)
        elif inner.kind == "bind_failed":
            self._notify_tray("端口冲突", inner.message)
        elif inner.kind == "core_gone":
            self._notify_tray("原生核心已退出", inner.detail)
        try:
            self._update_tooltip(self._build_telemetry())
        except Exception:
            pass

    def _on_log_record(self, record: LogRecordView) -> None:
        if self.page is None:
            # The log bus keeps its own ring buffer; main() re-seeds the panel
            # from it when a window is next built, so nothing is lost here.
            return
        self._enqueue_bounded(self.log_queue, record)

    def _handle_event(self, event: ControllerEvent) -> None:
        if event.kind == "engine" and event.engine_event is not None:
            inner = event.engine_event
            if inner.kind == "online":
                self._set_alert(f"已上线 · {inner.ip}", "保活循环运行中。")
                self._notify_tray("已上线", f"IP {inner.ip}")
            elif inner.kind == "login_failed":
                self._set_alert(f"认证失败：{inner.message}", inner.advice, color=self.palette.danger)
                self._notify_tray("认证失败", inner.message)
            elif inner.kind == "fatal":
                self._set_alert(f"需要处理：{inner.message}", inner.advice, color=self.palette.danger)
                self._notify_tray("需要处理", inner.message)
            elif inner.kind == "bind_failed":
                self._set_alert(inner.message, inner.detail, color=self.palette.danger)
                self._notify_tray("端口冲突", inner.message)
            elif inner.kind == "core_gone":
                self._on_core_gone(inner)
            elif inner.kind in ("challenge_failed", "keepalive_failed", "gave_up"):
                self._set_alert(inner.message, inner.detail, color=self.palette.amber)
            elif inner.kind == "state" and inner.message:
                if inner.state not in (EngineState.ONLINE,):
                    self.message_text and self._set_alert(inner.message)
            elif inner.kind == "stopped":
                self._set_alert("已停止认证。", "")
            self._ui_dirty = True
        elif event.kind == "update_available":
            info = (event.payload or {}).get("info")
            self._sync_update_banner()
            if info is not None and self.update_status_text is not None:
                self.update_status_text.value = f"发现新版本 v{info.version}（点击上方横幅查看详情）"
                self.update_status_text.style.color = self.palette.cyan
            if (event.payload or {}).get("manual") and info is not None:
                self._show_update_dialog(info)
            self._ui_dirty = True
        elif event.kind == "update_checked":
            payload = event.payload or {}
            err = payload.get("error") or ""
            info = payload.get("info")
            if err:
                if self.update_status_text is not None:
                    self.update_status_text.value = f"检查更新失败：{err}"
                    self.update_status_text.style.color = self.palette.amber
                self._flash(f"检查更新失败：{err}", False)
            elif payload.get("has_update") and info is not None:
                self._sync_update_banner()
                self._show_update_dialog(info)
            else:
                ver_note = f"当前 v{self.controller.version} 已是最新版本"
                if self.update_status_text is not None:
                    self.update_status_text.value = ver_note
                    self.update_status_text.style.color = self.palette.green
                self._flash(ver_note, True)
            self._ui_dirty = True
        elif event.kind == "tray_show":
            self._show_window()
        elif event.kind == "tray_toggle":
            if self.controller.online:
                self._on_logout(None)
            else:
                self._on_login(None)
        elif event.kind == "tray_reconnect":
            self._on_reconnect(None)
        elif event.kind == "tray_quit":
            self._quit()

    def _on_core_gone(self, inner) -> None:
        """The native core is gone: follow it, or bring it back.

        Quitting from the tray menu is the core's own gesture, and it means the
        program -- the tray icon the user just dismissed *is* the whole window
        in native mode, so leaving this process behind is precisely the
        "托盘退出后还有 JLU-DrCOM-NG.exe 残留" report.  A core that died by
        itself is a different event: nothing was asked for, so restart it, and
        when that fails close *without* the stop marker so a watchdog can bring
        the program back.
        """
        payload = inner.payload or {}
        exit_code = payload.get("exit_code")
        intentional = bool(payload.get("intentional")) or exit_code == 0
        if intentional:
            self._flash("原生核心已从托盘退出，客户端一并关闭。", True)
            self._quit()
            return
        engine = self.controller.engine
        restart = getattr(engine, "restart_daemon", None)
        restarted = False
        if callable(restart):
            try:
                restart()
                restarted = bool(getattr(engine, "is_running", False))
            except Exception as exc:
                self.controller.log.error("重启原生核心失败：%r", exc)
        if restarted:
            self._set_alert("原生核心已重新启动。", inner.detail, color=self.palette.amber)
            return
        self._set_alert(
            inner.message,
            f"{inner.detail} 客户端将随之退出，已设置看门狗时会自动重新拉起。",
            color=self.palette.danger,
        )
        self._quit(deliberate=False)

    def _notify_tray(self, title: str, message: str) -> None:
        if self._tray is not None:
            self._tray.notify(message, title)

    def _drain_logs(self) -> int:
        if self._log_paused:
            while True:
                try:
                    self.log_queue.get_nowait()
                    self._pending_log_count += 1
                except queue.Empty:
                    break
            return 0

        if self.active_view != "日志":
            # Off the Logs tab: discard queued notifications cleanly without
            # allocating Flet Text controls.  LogBus keeps the authoritative
            # ring buffer and _view_logs() rebuilds up to 400 rows on demand.
            while True:
                try:
                    self.log_queue.get_nowait()
                except queue.Empty:
                    break
            if len(self._log_rows) > 400:
                del self._log_rows[:-400]
            return 0

        appended = 0
        while appended < 60:
            try:
                record = self.log_queue.get_nowait()
            except queue.Empty:
                break
            row = self._log_row(record)
            self._log_rows.append(row)
            if self.log_list is not None:
                self.log_list.controls.append(row)
            appended += 1

        if len(self._log_rows) > 400:
            del self._log_rows[:-400]
        if self.log_list is not None and len(self.log_list.controls) > 400:
            del self.log_list.controls[:-400]
        return appended

    # ------------------------------------------------------------------
    # dashboard refresh
    # ------------------------------------------------------------------
    def _smooth(self, key: str, value: float | None, *, alpha: float | None = None) -> float | None:
        """Exponential moving average, so instruments do not twitch."""
        if value is None:
            return None
        alpha = self._ema_alpha if alpha is None else alpha
        previous = self._ema.get(key)
        smoothed = value if previous is None else previous + alpha * (value - previous)
        self._ema[key] = smoothed
        return smoothed

    def _build_telemetry(self) -> HudTelemetry:
        controller = self.controller
        engine = controller.engine
        state = engine.state if engine else EngineState.IDLE
        snapshot = controller.traffic.snapshot if controller.config.traffic.enabled else None

        # Which target the instrument points at is decided by the history, not
        # by dictionary order: it prefers the internet targets, so the reading
        # says something about loading a web page rather than about reaching
        # the campus gateway in one millisecond.
        quality = controller.probe.history.display_summary()

        stats = controller.stats
        today = stats.today()

        interval = max(1.0, controller.config.auth.keepalive_interval)
        phase = 0.0
        if engine and engine.is_online:
            phase = (engine.uptime_seconds() % interval) / interval

        return HudTelemetry(
            online=bool(engine and engine.is_online),
            state_label=STATE_LABELS.get(state, state.value),
            state_color=self.palette.state_color(state.value),
            ip=(engine.ip if engine else "") or "",
            account=controller.account.masked_account if controller.account else "",
            uptime=controller.uptime,
            rx_rate=self._smooth("rx_rate", snapshot.rx_rate if snapshot else 0.0) or 0.0,
            tx_rate=self._smooth("tx_rate", snapshot.tx_rate if snapshot else 0.0) or 0.0,
            session_rx=snapshot.total_rx if snapshot else 0,
            session_tx=snapshot.total_tx if snapshot else 0,
            rtt_ms=self._smooth("rtt", quality.get("rtt_ms")),
            loss_percent=self._smooth("loss", quality.get("loss_percent"), alpha=0.4),
            jitter_ms=self._smooth("jitter", quality.get("jitter_ms")),
            keepalive_phase=phase,
            drops=today.drops,
            attempts=engine.consecutive_failures if engine else 0,
        )

    def _sync_fatal_alert(self, telemetry) -> None:
        """Keep the banner honest when a poll, not an event, is what we see first.

        RemoteEngine emits one event on entering FATAL.  If the window was closed
        at that moment the event became a tray balloon, and a window built
        afterwards would otherwise show the cheerful default line above a red
        state -- the "只红不解释" report that started this fix.
        """
        if telemetry.state_label != STATE_LABELS[EngineState.FATAL]:
            self._fatal_alert_shown = False
            return
        if getattr(self, "_fatal_alert_shown", False) or self.message_text is None:
            return
        from ..remote_engine import REASON_ADVICE, REASON_TEXT

        reason = getattr(self.controller.engine, "last_reason", "") or ""
        message = "需要处理：" + (REASON_TEXT.get(reason) or "核心停下来等人工处理，但没有给出原因")
        self._set_alert(message, REASON_ADVICE.get(reason, ""), color=self.palette.danger)
        self._fatal_alert_shown = True

    def _refresh_dashboard(self) -> None:
        controller = self.controller
        telemetry = self._build_telemetry()
        self._telemetry = telemetry
        self._sync_fatal_alert(telemetry)

        stats = controller.stats
        today_seconds = stats.today().online_seconds + stats.unflushed_session_seconds
        dash_key = (
            telemetry.online,
            telemetry.state_label,
            telemetry.ip,
            int(telemetry.uptime),
            int(today_seconds),
            int(stats.week_seconds()),
            stats.today().drops,
            f"{telemetry.rx_rate:.0f}",
            f"{telemetry.tx_rate:.0f}",
            f"{telemetry.rtt_ms:.0f}" if telemetry.rtt_ms is not None else None,
            f"{telemetry.loss_percent:.0f}" if telemetry.loss_percent is not None else None,
            f"{telemetry.jitter_ms:.0f}" if telemetry.jitter_ms is not None else None,
            telemetry.session_rx // 4096,
            telemetry.session_tx // 4096,
            round(telemetry.keepalive_phase, 2),
            controller.last_error,
            telemetry.account,
            self._canvas_size,
        )
        if dash_key == self._last_dashboard_key and self._hud_signature is not None:
            return
        self._last_dashboard_key = dash_key
        self._ui_dirty = True

        # --- HUD canvas -------------------------------------------------
        if self.instrument_canvas is not None:
            signature = (
                telemetry.online,
                telemetry.state_label,
                f"{telemetry.rx_rate:.0f}",
                f"{telemetry.uptime:.0f}",
                f"{telemetry.rtt_ms:.0f}" if telemetry.rtt_ms is not None else None,
                f"{telemetry.loss_percent:.0f}" if telemetry.loss_percent is not None else None,
                f"{telemetry.jitter_ms:.0f}" if telemetry.jitter_ms is not None else None,
                round(telemetry.keepalive_phase, 2),
                telemetry.session_rx // 4096,
                telemetry.session_tx // 4096,
                telemetry.drops,
                self._canvas_size,
            )
            if signature != self._hud_signature:
                self._hud_signature = signature
                painter_key = (self._canvas_size, id(self.hud))
                if self._hud_painter is None or self._hud_painter_key != painter_key:
                    self._hud_painter = HudPainter(
                        self.hud, width=self._canvas_size[0], height=self._canvas_size[1]
                    )
                    self._hud_painter_key = painter_key
                self.instrument_canvas.shapes = self._hud_painter.render(
                    telemetry, phase=time.time() % 60, include_decor=False
                )
                self.instrument_canvas.width = self._canvas_size[0]
                self.instrument_canvas.height = self._canvas_size[1]

        # --- hero readouts ----------------------------------------------
        if self.hero_status is not None:
            self.hero_status.value = telemetry.state_label
            self.hero_status.style.color = telemetry.state_color
            self.hero_status.style.shadow = self._glow(telemetry.state_color, 14) if self.hud.glow else None
        if self.hero_ip is not None:
            self.hero_ip.value = telemetry.ip or "—"
        if self.hero_uptime is not None:
            self.hero_uptime.value = _format_uptime(telemetry.uptime)
        if self.hero_account is not None:
            masked = controller.masked_credentials()
            self.hero_account.value = masked["account"]
            self.hero_account.tooltip = f"MAC {masked['mac']}"

        # --- state pill ---------------------------------------------------
        if self.state_pill_text is not None and self.state_pill is not None:
            self.state_pill_text.value = telemetry.state_label
            self.state_pill_text.style.color = telemetry.state_color
            self.state_pill_text.style.shadow = self._glow(telemetry.state_color, 6) if self.hud.glow else None
            self.state_pill.border = ft.Border.all(1, telemetry.state_color)
            row = self.state_pill.content
            if isinstance(row, ft.Row) and row.controls:
                row.controls[0].bgcolor = telemetry.state_color

        # --- stats --------------------------------------------------------
        values = {
            "today": _format_uptime(today_seconds),
            "week": _format_uptime(stats.week_seconds()),
            "drops": str(stats.today().drops),
            "rtt": f"{telemetry.rtt_ms:.0f} ms" if telemetry.rtt_ms is not None else "—",
            "loss": f"{telemetry.loss_percent:.0f}%" if telemetry.loss_percent is not None else "—",
            "traffic": f"↓{format_bytes(telemetry.session_rx)} ↑{format_bytes(telemetry.session_tx)}",
        }
        for key, text in self.stat_cells.items():
            if key in values:
                text.value = values[key]

        self._update_phase()
        self._update_tooltip(telemetry)

    def _update_phase(self) -> None:
        if self.phase_bar is None:
            return
        engine = self.controller.engine
        if engine and engine.is_online:
            interval = max(1.0, self.controller.config.auth.keepalive_interval)
            self.phase_bar.value = (engine.uptime_seconds() % interval) / interval
        else:
            self.phase_bar.value = 0.0

    def _update_tooltip(self, telemetry: HudTelemetry) -> None:
        if self._tray is None:
            return
        if telemetry.online:
            mins = int(telemetry.uptime // 60)
            dur = f"{mins} 分钟" if mins > 0 else "刚刚上线"
            text = f"JLU DrCOM NG · 在线 {telemetry.ip} · {dur}"
            color = self.palette.online
        else:
            text = f"JLU DrCOM NG · {telemetry.state_label}"
            color = self.palette.offline
        if text != self._last_tooltip:
            self._last_tooltip = text
            self._tray.update(tooltip=text, color=color)

    #: Ignore size changes smaller than this.  Sub-pixel and 1-2 px wobble is
    #: what turned a resize into an endless measure/relayout loop.
    RESIZE_HYSTERESIS = 10.0
    #: Vertical share of the window the HUD panel gets.
    #: Everything in the window that is not the HUD: header, nav, the status
    #: card, the log panel, the action buttons and the stats row.  Measured off
    #: a real render -- a 780 px window (741 px client area) leaves about 327 px
    #: for the canvas.  Erring small is harmless because the HUD lays itself out
    #: from its own height; erring large hides the bottom of the instrument.
    HUD_CHROME_HEIGHT = 460.0
    HUD_MIN_HEIGHT = 320.0
    HUD_MAX_HEIGHT = 560.0

    def _desired_canvas_size(self) -> tuple[float, float]:
        """Canvas size: width from the real client area, height fixed.

        Only the width is dynamic.  Keeping the height constant means the
        container's height never depends on a measurement, which is what makes
        this impossible to turn into a measure/relayout loop.
        """
        page_width, _page_height = self._page_size
        if page_width <= 0:
            page_width = 1100.0  # first frame, before on_resize has fired
        # Page padding on both sides plus a little slack for the scrollbar.
        width = max(560.0, page_width - 2 * self.hud.pad - 34.0)
        return round(width), round(self._canvas_height)

    def _apply_canvas_size(self, *, force: bool = False) -> bool:
        """Resize the HUD canvases if the desired size moved enough."""
        width, height = self._desired_canvas_size()
        current_width, current_height = self._canvas_size
        if not force and (
            abs(width - current_width) < self.RESIZE_HYSTERESIS
            and abs(height - current_height) < self.RESIZE_HYSTERESIS
        ):
            return False

        self._canvas_size = (width, height)
        if self.decor_canvas is not None:
            self.decor_canvas.shapes = self._make_decor_shapes(width, height)
            self.decor_canvas.width = width
            self.decor_canvas.height = height
        if self.instrument_canvas is not None:
            self.instrument_canvas.width = width
            self.instrument_canvas.height = height
        if self.sweep_band is not None:
            self.sweep_band.width = width
        if self.canvas_host is not None:
            self.canvas_host.height = int(height)
        self.controller.log.debug(
            "HUD 画布尺寸调整为 %dx%d（页面 %s）", int(width), int(height), self._page_size
        )
        self._hud_signature = None  # force the next refresh to repaint
        return True

    async def _on_page_resize(self, event=None) -> None:
        """Window resize handler: record the real client size, then re-lay out."""
        try:
            width = float(getattr(event, "width", 0) or 0)
            height = float(getattr(event, "height", 0) or 0)
            if width > 0 and height > 0:
                self._page_size = (width, height)
            if self._apply_canvas_size():
                self._refresh_dashboard()
                self._safe_update()
        except Exception as exc:  # pragma: no cover - never break the UI loop
            self.controller.log.debug(f"处理窗口尺寸变化失败：{exc!r}")

    def _make_decor_shapes(self, width: float, height: float) -> list:
        painter = HudPainter(self.hud, width=width, height=height)
        painter.shapes = []
        painter.grid()
        painter.scanlines(phase=0.0)
        painter.frame_marks()
        return painter.shapes

    # ------------------------------------------------------------------
    # misc
    # ------------------------------------------------------------------
    def _safe_update(self) -> None:
        if self.page is None:
            return
        try:
            self.page.update()
        except Exception:
            pass

    def _run_before_exit(self) -> None:
        if getattr(self, "_before_exit_done", False):
            return
        self._before_exit_done = True
        cb = getattr(self, "_on_before_exit", None)
        if callable(cb):
            try:
                cb()
            except Exception:
                pass

    def shutdown_from_main_thread(self) -> None:
        """Quit cleanly when no window exists and the loop is still running.

        The tray thread cannot do this itself: there is no page to run the
        graceful destroy on, and ``os._exit`` from there would skip the port
        release.  Calling it on the main thread lets ``run_gui`` return normally
        instead.
        """
        self._run_before_exit()
        try:
            self.controller.stats.checkpoint(force=True)
        except Exception:
            pass
        try:
            from ..watchdog import StopMarker

            StopMarker(self.controller.data_dir).write()
        except Exception:
            pass
        if self._tray is not None:
            self._tray.stop()
            self._tray = None
        self.controller.shutdown()
        native_quit = getattr(self.controller.engine, "shutdown_daemon", None)
        if callable(native_quit):
            try:
                native_quit()
            except Exception:
                pass
        self._exit_now.set()

    def _quit(self, deliberate: bool = True) -> None:
        # No window means nothing to tear down: hand the decision to the
        # run_gui loop, which is parked in wait_for_show() and can exit
        # without the os._exit hammer.
        if self.page is None:
            self._quit_requested.set()
            self._show_requested.set()
            return

        # Tell the watchdog this exit was asked for.  Without it, "退出" in the
        # tray menu would be answered by the supervisor starting the app right
        # back up -- a fight the user cannot win.  An exit forced by a core that
        # died on its own is the opposite case: that one *wants* the restart,
        # so the marker stays unwritten.
        if deliberate:
            try:
                from ..watchdog import StopMarker

                StopMarker(self.controller.data_dir).write()
            except Exception:
                pass

        self._run_before_exit()
        if self._tray is not None:
            self._tray.stop()
            self._tray = None
        try:
            if self.page is not None:
                self.page.window.visible = True
                self.page.window.skip_task_bar = False
                # Release the intercept installed at startup, so nothing can
                # turn this exit into another close request.
                self.page.window.prevent_close = False
        except Exception:
            pass
        self.controller.shutdown()

        # In native mode "quit" means the program, tray icon included: the core
        # has to go too, or a windowless daemon would keep running with the very
        # icon the user just tried to get rid of.  (Quitting from the tray menu
        # arrives in C instead, which stops the daemon itself.)
        native_quit = getattr(self.controller.engine, "shutdown_daemon", None)
        if callable(native_quit):
            try:
                native_quit()
            except Exception:
                pass

        # Never let a wedged client keep the process (and port 61440) alive.
        # The event lets a completed shutdown stand the watchdog down, so it
        # cannot fire later against a process that already exited cleanly.
        self._exit_now.clear()
        threading.Thread(
            target=self._force_exit_after,
            args=(self.quit_watchdog_seconds,),
            daemon=True,
        ).start()
        try:
            self.page.run_task(self._finish_quit)
        except Exception:
            self._finish_quit_now()

    def _finish_quit_now(self) -> None:
        self._exit_now.set()
        self._hard_exit()

    async def _finish_quit(self) -> None:
        """Ask the client to close, then exit.

        ``Window.destroy()`` is a coroutine in Flet 1.0.  The old code called it
        without awaiting, so the coroutine was created and thrown away: the
        client was never told to close, ``os._exit`` killed Python immediately
        after, and the native window was left on screen with no backend.  The
        window looked alive, so every click on it (a tab, a button) silently did
        nothing -- which is how "点设置没反应" got reported.
        """
        try:
            if self.page is not None:
                await self._teardown_window()
                self._safe_update()
                # Give the client a moment to process the message before the
                # socket is torn down underneath it.
                await asyncio.sleep(0.2)
        except Exception:
            pass
        finally:
            self._terminate_flet_view()
            self._finish_quit_now()

    def _force_exit_after(self, delay: float) -> None:
        """Watchdog: exit if the graceful path has not finished within *delay*."""
        if delay and not self._exit_now.wait(delay):
            self._terminate_flet_view()
            self._hard_exit()

    @staticmethod
    def _hard_exit() -> None:
        """End the process for real.

        A separate method so tests can intercept it without patching ``os``
        globally -- which would also disarm the watchdog thread that exists
        precisely to guarantee this happens.
        """
        import os

        os._exit(0)


def _format_uptime(seconds: float) -> str:
    seconds = int(max(0, seconds))
    hours, remainder = divmod(seconds, 3600)
    minutes, secs = divmod(remainder, 60)
    return f"{hours:02d}:{minutes:02d}:{secs:02d}"


def run_gui(
    controller: AppController,
    *,
    minimized: bool = False,
    web: bool = False,
    port: int = 0,
    enable_tray: bool = True,
    wake_state: dict | None = None,
    on_before_exit: Callable[[], None] | None = None,
) -> None:
    """Start the Flet app (desktop window, or a local web view with ``web``)."""
    if wake_state and wake_state.get("pending"):
        minimized = False
    app = DrcomApp(
        controller,
        minimized=minimized,
        enable_tray=enable_tray,
        on_before_exit=on_before_exit,
    )
    if wake_state is not None:
        wake_state["handler"] = app._tray_show
        if wake_state.get("pending"):
            wake_state["pending"] = False
            app._tray_show()

    def target(page: ft.Page) -> None:
        page.run_task(app.main, page)

    if web:
        # Serve the same UI over HTTP on localhost.  Handy for remote/headless
        # machines, and it is how the UI can be inspected without a desktop.
        ft.run(
            target,
            view=ft.AppView.WEB_BROWSER,
            host="127.0.0.1",
            port=port or 8550,
            assets_dir=None,
        )
        return

    if sys.platform == "linux":
        # Match installer's jlu-drcom-ng.desktop so Wayland/X11 docks show our
        # app icon and title instead of a generic "flet" entry.
        os.environ.setdefault("FLET_APP_ID", "jlu-drcom-ng")

    # Track the active Flet desktop subprocess so _teardown_window() can
    # cleanly terminate a wedged Linux GTK/Wayland client if window.destroy()
    # fails to exit it.
    flet_desktop_mod = None
    orig_open_async = None
    try:
        import flet_desktop as _fd

        orig_open_async = getattr(_fd, "open_flet_view_async", None)
        if callable(orig_open_async):
            flet_desktop_mod = _fd

            async def _tracked_open_flet_view_async(*args, **kwargs):
                proc, pid_file = await orig_open_async(*args, **kwargs)
                app._view_proc = proc
                app._view_pid_file = pid_file
                return proc, pid_file

            _fd.open_flet_view_async = _tracked_open_flet_view_async
    except Exception:
        flet_desktop_mod = None
        orig_open_async = None

    # Each ft.run() blocks until its client process is gone.  Closing to the
    # tray destroys the client to reclaim its memory, so the window is rebuilt
    # from here on demand instead of ending the program.
    try:
        while True:
            app._view_proc = None
            app._view_pid_file = None
            ft.run(target, assets_dir=None)
            app._view_proc = None
            app._view_pid_file = None
            if not app.relaunch_wanted:
                return
            app.relaunch_wanted = False
            app.prepare_new_window()
            if not app.wait_for_show():
                app.shutdown_from_main_thread()
                return
    finally:
        if flet_desktop_mod is not None and orig_open_async is not None:
            flet_desktop_mod.open_flet_view_async = orig_open_async
