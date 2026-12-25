//! Native 2D Canvas 3-layer HUD instrument renderer.
//!
//! Geometry and color semantics follow `drcom/ui/hud.py`:
//! 1. Static decoration layer (64pt grid, 7pt scanlines, 4 corner L-frame marks)
//!    — redraws only when canvas dimensions, `hud_decorations`, or `high_contrast` change.
//! 2. UI-thread animated scanline sweep band (`AnimatedValue` + `bind_translate_y`)
//!    — zero engine wakeups per frame; stopped and hidden when `!scanline_animation`,
//!    `reduce_motion`, or `active_tab != Tab::Dashboard`.
//! 3. Dynamic instrument layer (FPV, pitch ladder, speed/uptime tapes with hysteresis,
//!    keepalive heading tape quantized to 5 deg, roll/bank arc, 4 scrimmed corner readouts,
//!    bottom mode bar) — fed by EMA-smoothed telemetry so gauges never twitch.

use std::f32::consts::PI;

use nsh_core::canvas::{CanvasTextAlign, CanvasTextBaseline};
use nsh_core::prelude::*;
use nsh_core::FontVariant;

use crate::store::{HudMetrics, Store, Tab};
use crate::ui::controls::{format_bytes_compact, format_duration_short};
use crate::ui::theme::{FONT_MONO, HudPalette, RADIUS, SIZE_BODY, SIZE_MICRO, palette_of};

const TOP_BAND: f32 = 78.0;
const BOTTOM_BAND: f32 = 62.0;
const TAPE_INSET: f32 = 104.0;
const LABEL_GAP: f32 = 8.0;
const RESIZE_HYSTERESIS: f32 = 8.0;
const EMA_ALPHA: f64 = 0.25;
const EMA_LOSS_ALPHA: f64 = 0.40;

#[derive(Debug, Clone)]
struct TapeScale {
    minimum: f64,
    step: f64,
}

impl TapeScale {
    fn new(minimum: f64) -> Self {
        Self {
            minimum,
            step: nice_step(minimum, 5.0),
        }
    }

    fn update(&mut self, value: f64, divisions: f64) -> f64 {
        let span = value.abs().max(self.minimum) * 2.6;
        if span > self.step * divisions * 1.6 || span < self.step * divisions * 0.45 {
            self.step = nice_step(span, divisions);
        }
        self.step
    }
}

fn nice_step(span: f64, target_divisions: f64) -> f64 {
    if span <= 0.0 {
        return 1.0;
    }
    let raw = span / target_divisions.max(1.0);
    let magnitude = 10.0_f64.powf(raw.log10().floor());
    for multiplier in [1.0, 2.0, 5.0, 10.0] {
        if raw <= magnitude * multiplier {
            return magnitude * multiplier;
        }
    }
    magnitude * 10.0
}

#[derive(Debug, Clone)]
struct HudState {
    speed_scale: TapeScale,
    alt_scale: TapeScale,
    rx_rate: Option<f64>,
    tx_rate: Option<f64>,
    rtt_ms: Option<f64>,
    loss_pct: Option<f64>,
    jitter_ms: Option<f64>,
}

impl Default for HudState {
    fn default() -> Self {
        Self {
            speed_scale: TapeScale::new(512.0),
            alt_scale: TapeScale::new(60.0),
            rx_rate: None,
            tx_rate: None,
            rtt_ms: None,
            loss_pct: None,
            jitter_ms: None,
        }
    }
}

fn ema(prev: Option<f64>, next: Option<f64>, alpha: f64) -> Option<f64> {
    match (prev, next) {
        (_, None) => None,
        (None, Some(v)) => Some(v),
        (Some(p), Some(v)) => Some(p + alpha * (v - p)),
    }
}

#[derive(Debug, Clone)]
struct SmoothedTelemetry {
    online: bool,
    state_label: &'static str,
    state_color: Hsla,
    ip: SharedString,
    account: SharedString,
    uptime: f64,
    rx_rate: f64,
    session_rx: u64,
    session_tx: u64,
    rtt_ms: Option<f64>,
    loss_pct: Option<f64>,
    jitter_ms: Option<f64>,
    keepalive_phase: f64,
    drops: u64,
    detail: SharedString,
}

impl HudState {
    fn smooth(&mut self, m: &HudMetrics, p: &HudPalette) -> SmoothedTelemetry {
        self.rx_rate = ema(self.rx_rate, Some(m.rx_rate), EMA_ALPHA);
        self.tx_rate = ema(self.tx_rate, Some(m.tx_rate), EMA_ALPHA);
        self.rtt_ms = ema(self.rtt_ms, m.rtt_ms, EMA_ALPHA);
        self.loss_pct = ema(self.loss_pct, m.loss_pct, EMA_LOSS_ALPHA);
        self.jitter_ms = ema(self.jitter_ms, m.jitter_ms, EMA_ALPHA);

        SmoothedTelemetry {
            online: m.online,
            state_label: m.state.label(),
            state_color: p.state_color(m.state),
            ip: m.ip.clone(),
            account: m.account_masked.clone(),
            uptime: m.uptime_secs,
            rx_rate: self.rx_rate.unwrap_or(0.0).max(0.0),
            session_rx: m.session_rx,
            session_tx: m.session_tx,
            rtt_ms: self.rtt_ms,
            loss_pct: self.loss_pct,
            jitter_ms: self.jitter_ms,
            keepalive_phase: m.keepalive_phase,
            drops: m.today_drops,
            detail: m.status_detail.clone(),
        }
    }
}

fn is_wide_char(c: char) -> bool {
    let code = c as u32;
    (0x1100..=0x115F).contains(&code)
        || (0x2E80..=0xA4CF).contains(&code)
        || (0xAC00..=0xD7A3).contains(&code)
        || (0xF900..=0xFAFF).contains(&code)
        || (0xFE30..=0xFE6F).contains(&code)
        || (0xFF00..=0xFF60).contains(&code)
        || (0xFFE0..=0xFFE6).contains(&code)
        || (0x20000..=0x3FFFD).contains(&code)
}

fn text_advance(s: &str, size: f32) -> f32 {
    s.chars()
        .map(|c| size * if is_wide_char(c) { 1.0 } else { 0.62 })
        .sum()
}

fn stroke_line(p: Painter, x1: f32, y1: f32, x2: f32, y2: f32) -> Painter {
    p.begin_path().move_to(x1, y1).line_to(x2, y2).stroke()
}

fn stroke_rect(p: Painter, x: f32, y: f32, w: f32, h: f32) -> Painter {
    p.stroke_rect(Bounds::new(point(px(x), px(y)), size(px(w), px(h))))
}

fn font_spec(size_pt: f32, bold: bool) -> String {
    if bold {
        format!("600 {size_pt:.0}px {FONT_MONO}")
    } else {
        format!("{size_pt:.0}px {FONT_MONO}")
    }
}

fn fmt_ms(v: Option<f64>) -> String {
    match v {
        Some(ms) => format!("{ms:.0}ms"),
        None => "--".to_owned(),
    }
}

fn fmt_rate(bps: f64) -> String {
    format!("{}/s", format_bytes_compact(bps))
}

fn draw_text(
    p: Painter,
    text: &str,
    x: f32,
    y: f32,
    color: Hsla,
    size_pt: f32,
    align: CanvasTextAlign,
    bold: bool,
    glow: bool,
) -> Painter {
    let mut p = p
        .save()
        .font(&font_spec(size_pt, bold))
        .font_variant_numeric(FontVariant(FontVariant::TABULAR_NUMS))
        .text_align(align)
        .text_baseline(CanvasTextBaseline::Top)
        .fill_color(color);
    if glow {
        p = p.shadow(color, px(4.0), point(px(0.0), px(0.0)));
    }
    p.fill_text(text, x, y).restore()
}

fn draw_value_box(
    p: Painter,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    value: &str,
    pal: &HudPalette,
    accent: Hsla,
    align: CanvasTextAlign,
) -> Painter {
    let p = p
        .fill_color(pal.panel_sunk)
        .fill_rect(x, y, w, h)
        .stroke_color(accent)
        .line_width(1.5);
    let p = stroke_rect(p, x, y, w, h);
    let pad = 7.0;
    let tx = match align {
        CanvasTextAlign::Right => x + w - pad,
        CanvasTextAlign::Center => x + w / 2.0,
        _ => x + pad,
    };
    let ty = y + (h - SIZE_BODY) / 2.0;
    draw_text(p, value, tx, ty, accent, SIZE_BODY, align, true, !pal.high_contrast)
}

// ---------------------------------------------------------------------------
// Layer 1: Static decoration layer
// ---------------------------------------------------------------------------

fn paint_decor(w: f32, h: f32, pal: &HudPalette, show_decor: bool) -> Painter {
    let mut p = Painter::new()
        .fill_color(pal.panel_sunk)
        .fill_rect(0.0, 0.0, w, h);

    if show_decor {
        // 64pt grid
        p = p.stroke_color(pal.grid).line_width(1.0);
        let mut y = 64.0;
        while y < h {
            p = stroke_line(p, 0.0, y, w, y);
            y += 64.0;
        }
        let mut x = 64.0;
        while x < w {
            p = stroke_line(p, x, 0.0, x, h);
            x += 64.0;
        }

        // 7pt subtle scanlines
        p = p.stroke_color(pal.scanline).line_width(1.0);
        let mut sy = 0.0;
        while sy < h {
            p = stroke_line(p, 0.0, sy, w, sy);
            sy += 7.0;
        }

        // 4 corner L-frame marks
        p = p.stroke_color(pal.border).line_width(2.0);
        let len = 26.0;
        let inset = 10.0;
        for (fx, fy, dx, dy) in [
            (inset, inset, 1.0, 1.0),
            (w - inset, inset, -1.0, 1.0),
            (inset, h - inset, 1.0, -1.0),
            (w - inset, h - inset, -1.0, -1.0),
        ] {
            p = stroke_line(p, fx, fy, fx + dx * len, fy);
            p = stroke_line(p, fx, fy, fx, fy + dy * len);
        }
    }

    p
}

// ---------------------------------------------------------------------------
// Layer 3: Dynamic instruments layer
// ---------------------------------------------------------------------------

fn paint_heading_tape(mut p: Painter, w: f32, pal: &HudPalette, t: &SmoothedTelemetry) -> Painter {
    let y = 48.0;
    let (mut left, mut right) = (268.0, w - 268.0);
    if right - left < 170.0 {
        left = w * 0.24;
        right = w * 0.76;
    }
    if right - left < 90.0 {
        return p;
    }

    let glow = !pal.high_contrast;
    p = p.stroke_color(pal.cyan).line_width(1.4);
    p = stroke_line(p, left, y, right, y);

    let degrees = (t.keepalive_phase.rem_euclid(1.0)) * 360.0;
    let reference = (degrees / 5.0).round() * 5.0; // quantized to 5 deg for stability
    let ppd = (right - left) / 120.0;
    let mid = (left + right) / 2.0;

    for tick in (-60..=60).step_by(10) {
        let x = mid + tick as f32 * ppd;
        if x < left - 1.0 || x > right + 1.0 {
            continue;
        }
        let major = tick % 30 == 0;
        p = p.line_width(if major { 1.4 } else { 1.0 }).stroke_color(pal.cyan);
        p = stroke_line(p, x, y, x, y - if major { 10.0 } else { 6.0 });
        if major {
            let deg_label = ((reference as i32 + tick).rem_euclid(360)) as u32;
            p = draw_text(
                p,
                &format!("{deg_label:03}"),
                x,
                y - 25.0,
                pal.cyan,
                SIZE_MICRO + 1.0,
                CanvasTextAlign::Center,
                true,
                glow,
            );
        }
    }

    // Center green marker & quantized bug square
    p = p.stroke_color(pal.green).line_width(2.4);
    p = stroke_line(p, mid, y, mid, y - 15.0);

    let rel = if reference <= 180.0 {
        reference
    } else {
        reference - 360.0
    };
    let bug_x = (mid + rel as f32 * ppd).clamp(left, right);
    p = p.fill_color(pal.green).fill_rect(bug_x - 3.0, y + 3.0, 6.0, 6.0);

    draw_text(
        p,
        "保活",
        left - 12.0,
        y - 9.0,
        pal.cyan,
        SIZE_MICRO + 1.0,
        CanvasTextAlign::Right,
        true,
        glow,
    )
}

fn paint_bank_arc(
    mut p: Painter,
    cx: f32,
    cy: f32,
    radius: f32,
    pal: &HudPalette,
    t: &SmoothedTelemetry,
) -> Painter {
    let loss = t.loss_pct.unwrap_or(0.0);
    let bank = (loss * 4.5 - 22.5).clamp(-45.0, 45.0) as f32;
    let glow = !pal.high_contrast;

    for mark_angle in [-45_i32, -30, -15, 0, 15, 30, 45] {
        let major = mark_angle % 30 == 0;
        let sweep = if major { 3.5_f32 } else { 2.0_f32 };
        let start_rad = (-90.0 + mark_angle as f32 - sweep / 2.0).to_radians();
        let end_rad = start_rad + sweep.to_radians();
        p = p
            .stroke_color(pal.cyan)
            .line_width(if major { 3.0 } else { 1.8 })
            .begin_path()
            .arc(cx, cy, radius, start_rad, end_rad)
            .stroke();
    }

    let angle_rad = (-90.0 + bank).to_radians();
    let (inner, outer) = (radius - 20.0, radius - 7.0);
    p = p.stroke_color(pal.green).line_width(3.0);
    p = stroke_line(
        p,
        cx + inner * angle_rad.cos(),
        cy + inner * angle_rad.sin(),
        cx + outer * angle_rad.cos(),
        cy + outer * angle_rad.sin(),
    );

    // Label sits cleanly on a tiny dark backing so pitch rungs never clash with it
    let label = "滚转 / 丢包";
    let lw = text_advance(label, SIZE_MICRO + 1.0) + 10.0;
    let ly = cy - radius - 22.0;
    p = p.fill_color(pal.panel_sunk).fill_rect(cx - lw / 2.0, ly - 1.0, lw, 16.0);
    draw_text(
        p,
        label,
        cx,
        ly,
        pal.cyan,
        SIZE_MICRO + 1.0,
        CanvasTextAlign::Center,
        true,
        glow,
    )
}

fn paint_pitch_ladder(
    mut p: Painter,
    cx: f32,
    cy: f32,
    h: f32,
    bank_radius: f32,
    pal: &HudPalette,
    t: &SmoothedTelemetry,
) -> Painter {
    let glow = !pal.high_contrast;
    let ppd = ((h - TOP_BAND - BOTTOM_BAND) / 40.0).max(3.0);
    let pitch = t
        .rtt_ms
        .map(|rtt| ((rtt - 25.0) / 5.0).clamp(-15.0, 15.0) as f32)
        .unwrap_or(0.0);
    let bank_label_y = cy - bank_radius - 22.0;

    for degrees in (-20..=20).step_by(5) {
        if degrees == 0 {
            continue;
        }
        let y = cy - (degrees as f32 - pitch) * ppd;
        if y < TOP_BAND || y > h - BOTTOM_BAND {
            continue;
        }
        // Keep the top rung clear of the bank arc label band
        let major = degrees % 10 == 0;
        let half = if major { 96.0 } else { 70.0 };
        let inner_gap = if (y - bank_label_y).abs() < 14.0 {
            46.0
        } else {
            34.0
        };

        p = p
            .stroke_color(pal.cyan)
            .line_width(if major { 1.6 } else { 1.2 });
        if degrees < 0 {
            p = p.line_dash(&[px(6.0), px(5.0)]);
        } else {
            p = p.line_dash(&[]);
        }

        let tip = if degrees > 0 { -7.0 } else { 7.0 };
        p = stroke_line(p, cx - half, y, cx - inner_gap, y);
        p = stroke_line(p, cx + inner_gap, y, cx + half, y);
        p = stroke_line(p, cx - half, y, cx - half, y + tip);
        p = stroke_line(p, cx + half, y, cx + half, y + tip);

        if major {
            p = p.line_dash(&[]);
            let lbl = format!("{degrees:+}");
            p = draw_text(
                p,
                &lbl,
                cx - half - 8.0,
                y - 7.0,
                pal.cyan,
                SIZE_MICRO + 1.0,
                CanvasTextAlign::Right,
                true,
                glow,
            );
            p = draw_text(
                p,
                &lbl,
                cx + half + 8.0,
                y - 7.0,
                pal.cyan,
                SIZE_MICRO + 1.0,
                CanvasTextAlign::Left,
                true,
                glow,
            );
        }
    }

    p.line_dash(&[])
}

fn paint_fpv(mut p: Painter, cx: f32, cy: f32, pal: &HudPalette, t: &SmoothedTelemetry) -> Painter {
    let color = if t.online { pal.green } else { pal.offline };
    let r = 12.0;

    p = p.stroke_color(color).fill_color(color);
    if t.online {
        p = p
            .line_width(2.4)
            .begin_path()
            .arc(cx, cy, r, 0.0, 2.0 * PI)
            .stroke()
            .begin_path()
            .arc(cx, cy, 2.5, 0.0, 2.0 * PI)
            .fill();
    } else {
        for start_deg in [30.0_f32, 150.0, 270.0] {
            let s = start_deg.to_radians();
            let e = (start_deg + 80.0).to_radians();
            p = p
                .line_width(2.0)
                .begin_path()
                .arc(cx, cy, r, s, e)
                .stroke();
        }
        p = p.line_width(2.0);
        p = stroke_line(p, cx - 15.0, cy, cx - 5.0, cy);
        p = stroke_line(p, cx + 5.0, cy, cx + 15.0, cy);
    }

    // Wings & tail fin
    p = p.line_width(2.6);
    p = stroke_line(p, cx - 44.0, cy + 8.0, cx - 15.0, cy + 8.0);
    p = stroke_line(p, cx + 15.0, cy + 8.0, cx + 44.0, cy + 8.0);
    p = stroke_line(p, cx - 44.0, cy + 8.0, cx - 44.0, cy + 2.0);
    p = stroke_line(p, cx + 44.0, cy + 8.0, cx + 44.0, cy + 2.0);
    p = p.line_width(1.8);
    stroke_line(p, cx, cy - 32.0, cx, cy - 18.0)
}

fn paint_speed_tape(
    mut p: Painter,
    x: f32,
    h: f32,
    pal: &HudPalette,
    t: &SmoothedTelemetry,
    scale_state: &mut TapeScale,
) -> Painter {
    let glow = !pal.high_contrast;
    let top = TOP_BAND;
    let bottom = (h - BOTTOM_BAND).max(top + 80.0);
    p = p.stroke_color(pal.cyan).line_width(1.4);
    p = stroke_line(p, x, top, x, bottom);
    p = stroke_line(p, x + 9.0, top, x + 9.0, bottom);
    p = draw_text(
        p,
        "下行速率",
        x - 10.0,
        top - 22.0,
        pal.cyan,
        SIZE_MICRO + 1.0,
        CanvasTextAlign::Right,
        true,
        glow,
    );

    let value = t.rx_rate.max(0.0);
    let step = scale_state.update(value, 6.0);
    let center = (top + bottom) / 2.0;
    let scale = ((bottom - top) as f64) / (step * 6.0).max(1.0);
    let start_tick = ((value - step * 3.0) / step).floor() * step;

    for idx in 0..7 {
        let tv = start_tick + idx as f64 * step;
        if tv < 0.0 {
            continue;
        }
        let y = center + ((value - tv) * scale) as f32;
        if y < top - 4.0 || y > bottom + 4.0 {
            continue;
        }
        if idx % 2 == 1 {
            p = p.stroke_color(pal.cyan).line_width(1.0);
            p = stroke_line(p, x + 9.0, y, x + 14.0, y);
        } else {
            p = p.stroke_color(pal.cyan).line_width(1.2);
            p = stroke_line(p, x + 9.0, y, x + 18.0, y);
            p = draw_text(
                p,
                &fmt_rate(tv),
                x + 24.0,
                y - 7.0,
                pal.cyan,
                SIZE_MICRO + 1.0,
                CanvasTextAlign::Left,
                false,
                glow,
            );
        }
    }

    draw_value_box(
        p,
        x - 84.0,
        center - 13.0,
        88.0,
        26.0,
        &fmt_rate(value),
        pal,
        pal.green,
        CanvasTextAlign::Left,
    )
}

fn paint_altitude_tape(
    mut p: Painter,
    x: f32,
    h: f32,
    pal: &HudPalette,
    t: &SmoothedTelemetry,
    scale_state: &mut TapeScale,
) -> Painter {
    let glow = !pal.high_contrast;
    let top = TOP_BAND;
    let bottom = (h - BOTTOM_BAND).max(top + 80.0);
    p = p.stroke_color(pal.cyan).line_width(1.4);
    p = stroke_line(p, x, top, x, bottom);
    p = stroke_line(p, x - 9.0, top, x - 9.0, bottom);
    p = draw_text(
        p,
        "在线时长",
        x + 10.0,
        top - 22.0,
        pal.cyan,
        SIZE_MICRO + 1.0,
        CanvasTextAlign::Left,
        true,
        glow,
    );

    let value = t.uptime.max(0.0);
    let step = scale_state.update(value, 6.0);
    let center = (top + bottom) / 2.0;
    let scale = ((bottom - top) as f64) / (step * 6.0).max(1.0);
    let start_tick = ((value - step * 3.0) / step).floor() * step;

    for idx in 0..7 {
        let tv = (start_tick + idx as f64 * step).max(0.0);
        let y = center + ((value - tv) * scale) as f32;
        if y < top - 4.0 || y > bottom + 4.0 {
            continue;
        }
        if idx % 2 == 1 {
            p = p.stroke_color(pal.cyan).line_width(1.0);
            p = stroke_line(p, x - 14.0, y, x - 9.0, y);
        } else {
            p = p.stroke_color(pal.cyan).line_width(1.2);
            p = stroke_line(p, x - 18.0, y, x - 9.0, y);
            p = draw_text(
                p,
                &format_duration_short(tv),
                x - 24.0,
                y - 7.0,
                pal.cyan,
                SIZE_MICRO + 1.0,
                CanvasTextAlign::Right,
                false,
                glow,
            );
        }
    }

    draw_value_box(
        p,
        x - 4.0,
        center - 13.0,
        88.0,
        26.0,
        &format_duration_short(value),
        pal,
        pal.green,
        CanvasTextAlign::Right,
    )
}

fn paint_corner_readout(
    mut p: Painter,
    w: f32,
    h: f32,
    right: bool,
    bottom: bool,
    pal: &HudPalette,
    lines: &[(&str, String)],
) -> Painter {
    let line_h = 20.0;
    let size_val = SIZE_BODY;
    let size_key = SIZE_MICRO + 1.0;

    let widest_val = lines
        .iter()
        .map(|(_, v)| text_advance(v, size_val))
        .fold(0.0_f32, f32::max);
    let widest_key = lines
        .iter()
        .map(|(k, _)| text_advance(k, size_key))
        .fold(0.0_f32, f32::max);

    let total = lines.len() as f32 * line_h;
    let base_y = if bottom { h - 14.0 - total } else { 12.0 };
    let base_x = if right { w - 18.0 } else { 18.0 };

    let key_offset = (widest_key + LABEL_GAP).max(58.0);
    let content_w = widest_val + LABEL_GAP + widest_key;
    let box_w = (content_w + 26.0).max(190.0);
    let box_h = total + 8.0;
    let box_x = if right {
        base_x - box_w + 8.0
    } else {
        base_x - 8.0
    };

    p = p
        .fill_color(pal.panel_sunk)
        .fill_rect(box_x, base_y - 4.0, box_w, box_h)
        .stroke_color(pal.border)
        .line_width(1.0);
    p = stroke_rect(p, box_x, base_y - 4.0, box_w, box_h);

    for (idx, (k, v)) in lines.iter().enumerate() {
        let y = base_y + idx as f32 * line_h;
        if right {
            p = draw_text(
                p,
                v,
                base_x,
                y,
                pal.text,
                size_val,
                CanvasTextAlign::Right,
                true,
                false,
            );
            p = draw_text(
                p,
                k,
                base_x - widest_val - LABEL_GAP,
                y + 1.0,
                pal.text_muted,
                size_key,
                CanvasTextAlign::Right,
                false,
                false,
            );
        } else {
            p = draw_text(
                p,
                k,
                base_x,
                y + 1.0,
                pal.text_muted,
                size_key,
                CanvasTextAlign::Left,
                false,
                false,
            );
            p = draw_text(
                p,
                v,
                base_x + key_offset,
                y,
                pal.text,
                size_val,
                CanvasTextAlign::Left,
                true,
                false,
            );
        }
    }

    p
}

fn paint_mode_bar(
    mut p: Painter,
    w: f32,
    h: f32,
    pal: &HudPalette,
    t: &SmoothedTelemetry,
) -> Painter {
    let y = h - 18.0;
    let left = w * 0.30;
    let right = w * 0.70;
    p = p.stroke_color(pal.border).line_width(1.0);
    p = stroke_line(p, left, y - 10.0, right, y - 10.0);
    p = draw_text(
        p,
        "状态",
        left,
        y - 5.0,
        pal.text_muted,
        SIZE_MICRO + 1.0,
        CanvasTextAlign::Left,
        false,
        false,
    );
    p = draw_text(
        p,
        t.state_label,
        left + 40.0,
        y - 6.0,
        t.state_color,
        SIZE_BODY,
        CanvasTextAlign::Left,
        true,
        !pal.high_contrast,
    );
    if !t.detail.is_empty() {
        let short: String = t.detail.chars().take(24).collect();
        p = draw_text(
            p,
            &short,
            right,
            y - 5.0,
            pal.text_dim,
            SIZE_MICRO,
            CanvasTextAlign::Right,
            false,
            false,
        );
    }
    p
}

fn paint_instruments(
    w: f32,
    h: f32,
    pal: &HudPalette,
    t: &SmoothedTelemetry,
    state: &mut HudState,
) -> Painter {
    let cx = w / 2.0;
    let cy = h / 2.0;
    let bank_radius = (h * 0.24).min(96.0);

    let mut p = Painter::new();
    p = paint_heading_tape(p, w, pal, t);
    p = paint_bank_arc(p, cx, cy, bank_radius, pal, t);
    p = paint_pitch_ladder(p, cx, cy, h, bank_radius, pal, t);
    p = paint_fpv(p, cx, cy, pal, t);
    p = paint_speed_tape(p, TAPE_INSET, h, pal, t, &mut state.speed_scale);
    p = paint_altitude_tape(p, w - TAPE_INSET, h, pal, t, &mut state.alt_scale);

    let loss_str = match t.loss_pct {
        Some(l) => format!("{l:.0}%"),
        None => "--".to_owned(),
    };
    let acc_str = if t.account.is_empty() {
        "--------".to_owned()
    } else {
        t.account.to_string()
    };
    let ip_str = if t.ip.is_empty() {
        "--".to_owned()
    } else {
        t.ip.to_string()
    };

    p = paint_corner_readout(
        p,
        w,
        h,
        false,
        false,
        pal,
        &[("延迟", fmt_ms(t.rtt_ms)), ("抖动", fmt_ms(t.jitter_ms))],
    );
    p = paint_corner_readout(
        p,
        w,
        h,
        true,
        false,
        pal,
        &[("丢包", loss_str), ("掉线", t.drops.to_string())],
    );
    p = paint_corner_readout(
        p,
        w,
        h,
        false,
        true,
        pal,
        &[
            ("接收", format_bytes_compact(t.session_rx as f64)),
            ("发送", format_bytes_compact(t.session_tx as f64)),
        ],
    );
    p = paint_corner_readout(
        p,
        w,
        h,
        true,
        true,
        pal,
        &[("账号", acc_str), ("IP", ip_str)],
    );

    p = paint_mode_bar(p, w, h, pal, t);

    // Outer hairline frame
    p = p.stroke_color(pal.border).line_width(1.0);
    stroke_rect(p, 0.5, 0.5, w - 1.0, h - 1.0)
}

// ---------------------------------------------------------------------------
// Public 3-layer HUD view
// ---------------------------------------------------------------------------

pub fn hud_view(store: Store) -> impl IntoElement {
    let width_sig = signal(960.0_f32);
    let height_sig = signal(340.0_f32);
    let hud_state = stored(HudState::default());

    // Layer 2: UI-thread scanline sweep animation (zero engine wakeups!)
    let sweep_y = animated_value(-40.0);
    let sweep_running = stored(None::<Animation>);

    effect(move || {
        let active = store.scanline_animation()
            && store.hud_decorations()
            && store.active_tab.get() == Tab::Dashboard
            && !reduce_motion();
        let h = height_sig.get();

        if let Some(prev) = sweep_running.replace(None) {
            prev.stop();
        }
        if active && h > 40.0 {
            sweep_y.set(-40.0);
            let anim = Animation::sequence([
                Animation::timing(&sweep_y, h + 40.0, Timing::new(4200.0, Easing::Linear)),
                Animation::timing(&sweep_y, -40.0, Timing::new(0.0, Easing::Linear)),
            ])
            .looped(None);
            anim.start();
            sweep_running.replace(Some(anim));
        } else {
            sweep_y.set(-40.0);
        }
    });

    view()
        .relative()
        .w_full()
        .flex_1()
        .min_h(px(290.0))
        .rounded(px(RADIUS))
        .border_1()
        .border_color(move || palette_of(store).border)
        .bg(move || palette_of(store).panel_sunk)
        .overflow_hidden()
        .label("HUD 实时遥测仪表盘")
        .on_layout(move |bounds: &Bounds<Points>| {
            let nw = bounds.size.width.0.max(260.0);
            let nh = bounds.size.height.0.max(200.0);
            if (nw - width_sig.get_untracked()).abs() >= RESIZE_HYSTERESIS {
                width_sig.set(nw.round());
            }
            if (nh - height_sig.get_untracked()).abs() >= RESIZE_HYSTERESIS {
                height_sig.set(nh.round());
            }
        })
        // Layer 1: Static decoration canvas (redraws only on resize/decor/contrast)
        .child(
            canvas(move || {
                let w = width_sig.get();
                let h = height_sig.get();
                let pal = palette_of(store);
                let decor = store.hud_decorations();
                paint_decor(w, h, &pal, decor)
            })
            .absolute()
            .inset_0(),
        )
        // Layer 2: UI-thread scanline sweep band
        .child(
            view()
                .absolute()
                .left(px(0.0))
                .right(px(0.0))
                .top(px(0.0))
                .h(px(2.0))
                .bg(move || palette_of(store).glow_soft)
                .style_when(
                    move || {
                        !store.scanline_animation()
                            || !store.hud_decorations()
                            || store.active_tab.get() != Tab::Dashboard
                            || reduce_motion()
                    },
                    |s| s.hidden(),
                )
                .bind_translate_y(&sweep_y),
        )
        // Layer 3: Dynamic instrument canvas
        .child(
            canvas(move || {
                let w = width_sig.get();
                let h = height_sig.get();
                let pal = palette_of(store);
                let metrics = store.hud_metrics.get();
                let mut st = hud_state.get();
                let smoothed = st.smooth(&metrics, &pal);
                let painter = paint_instruments(w, h, &pal, &smoothed, &mut st);
                hud_state.replace(st);
                painter
            })
            .absolute()
            .inset_0(),
        )
}
