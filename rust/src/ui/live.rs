//! Overview tab: the connector, the numbers that matter, the pin history (1 minute to an hour).

use eframe::egui::{self, Align2, Color32, Pos2, Rect, Sense, Stroke, Vec2};

use super::theme::{self, Theme};
use super::thermal::{self, Thermal};
use super::widgets::{self as w, Tile};
use crate::protocol::{Live, PinBucket, ResponseMode, SagStatus, Settings, Status, PIN_TREND_BUCKET_SECONDS};

/// The chart's periods in minutes. Up to 5 the chart draws every sample (`Live::history`);
/// beyond, the service's 5 s buckets (`Request::PinTrend`).
pub const PERIODS: [u32; 5] = [1, 5, 15, 30, 60];
/// The longest period drawn from every sample.
pub const FINE_MINUTES: u32 = 5;

/// A period from ui.json, or the default when it is not one of PERIODS.
pub fn period(minutes: u32) -> u32 {
    if PERIODS.contains(&minutes) {
        minutes
    } else {
        FINE_MINUTES
    }
}

fn period_label(minutes: u32) -> String {
    if minutes == 60 {
        "1 h".into()
    } else {
        format!("{minutes} min")
    }
}

/// Time-axis ticks for a period: the step between them, in seconds.
fn tick_step(seconds: f64) -> f64 {
    match seconds as u32 {
        0..=60 => 15.0,
        61..=300 => 60.0,
        301..=1800 => 300.0,
        _ => 600.0,
    }
}

fn tick_label(ago: f64) -> String {
    let ago = ago.round() as u32;
    match ago {
        0 => "now".into(),
        1..=59 => format!("-{ago}s"),
        3600 => "-1h".into(),
        _ => format!("-{}m", ago / 60),
    }
}

/// One point of the chart: (unix seconds, busiest pin's amps, its 1-based number, quietest pin's amps).
pub type Point = (f64, f64, u8, f64);

/// What the chart draws for `seconds` back from `now`: every sample for the short periods, the
/// trend's buckets (at their middle, never past now) for the long ones, and every sample while the
/// trend has not arrived.
pub fn series(l: &Live, trend: &[PinBucket], seconds: f64, now: f64) -> Vec<Point> {
    if seconds <= f64::from(FINE_MINUTES * 60) || trend.is_empty() {
        return l
            .history
            .iter()
            .filter(|(ts, a)| now - ts <= seconds && !a.is_empty())
            .map(|(ts, a)| {
                let (i, hi) = a.iter().enumerate().fold((0, f64::MIN), |m, (i, &v)| if v > m.1 { (i, v) } else { m });
                (*ts, hi, i as u8 + 1, a.iter().cloned().fold(f64::MAX, f64::min))
            })
            .collect();
    }
    trend
        .iter()
        .map(|b| ((b.ts + PIN_TREND_BUCKET_SECONDS / 2.0).min(now), b.max_amps, b.max_pin, b.min_amps))
        .filter(|(ts, ..)| now - ts <= seconds)
        .collect()
}

/// The highest current in the series, and where: the first one on a tie.
pub fn peak(points: &[Point]) -> Option<Point> {
    points.iter().cloned().reduce(|a, b| if b.1 > a.1 { b } else { a })
}

/// The peak the chart marks: none until there is a line to put it on (two points), and none
/// at 0 A (an idle or unplugged card has no peak worth naming).
pub fn chart_peak(points: &[Point]) -> Option<Point> {
    if points.len() < 2 {
        return None;
    }
    peak(points).filter(|p| p.1 > 0.0)
}

/// The peak's legend entry: its value and pin, in the colour of the tier it reached.
pub fn peak_legend(t: &Theme, amps: f64, pin: u8, s: &Settings) -> (String, Color32) {
    (format!("peak {amps:.1} A · Pin{pin}"), amps_color(t, amps, s).unwrap_or(t.text))
}

/// Tests: where the last frame put the chart's parts, so a test can click a period button
/// and check the peak's dot. Written by the chart on the test's own thread.
#[cfg(test)]
#[derive(Clone, Default)]
pub struct Drawn {
    pub buttons: Vec<(u32, Rect)>,
    pub plot: Option<Rect>,
    pub peak_dot: Option<Pos2>,
    pub legend: Option<String>,
}

#[cfg(test)]
thread_local! {
    pub static DRAWN: std::cell::RefCell<Drawn> = std::cell::RefCell::default();
}

/// Indexes of pins far below the busiest one, by the imbalance check's own rule. Tier
/// colours alone would paint a burnt-open 0 A pin as cool and fine.
pub fn low_pins(pins: &[(String, f64)], s: &Settings) -> Vec<bool> {
    let hi = pins.iter().map(|p| p.1).fold(f64::MIN, f64::max);
    if pins.is_empty() || hi < s.imbalance_min_amps || hi <= 0.0 {
        return vec![false; pins.len()];
    }
    pins.iter()
        .map(|&(_, a)| hi - a >= s.imbalance_delta_amps || (hi - a) / hi * 100.0 >= s.imbalance_percent)
        .collect()
}

/// The status tag in the thermal view's corner.
fn badge(l: &Live) -> (String, Color32) {
    let c = |r, g, b| Color32::from_rgb(r, g, b);
    if l.paused {
        return ("UNPROTECTED".into(), w::rgb(Status::Paused.color()));
    }
    match l.status {
        Status::Shutdown => ("DANGER".into(), c(255, 64, 64)),
        _ if l.engaged => (format!("PROTECTING · TIER {}", l.engaged_tier.unwrap_or(1)), c(255, 106, 60)),
        Status::Over => ("WARNING".into(), c(255, 170, 0)),
        _ if l.imbalance_active => ("IMBALANCE".into(), c(255, 190, 40)),
        Status::Error | Status::Missing => ("UNKNOWN".into(), c(180, 140, 255)),
        _ => ("SAFE".into(), c(90, 255, 140)),
    }
}

/// Colour for a current against the tiers: plain, pending, danger.
pub fn amps_color(t: &Theme, amps: f64, s: &Settings) -> Option<Color32> {
    if amps >= s.critical_amps {
        Some(t.danger)
    } else if amps >= s.threshold_amps {
        Some(t.pending)
    } else {
        None
    }
}

/// The pin chart's state, kept by the app: the period (from ui.json) and the last trend.
pub struct Chart<'a> {
    pub minutes: &'a mut u32,
    pub trend: &'a [PinBucket],
}

/// Returns true when the person asked to edit the protection settings.
pub fn show(
    ui: &mut egui::Ui,
    t: &Theme,
    live: Option<&Live>,
    mirror: bool,
    thermal: &mut Thermal,
    chart: Chart,
) -> bool {
    let empty = Live::default();
    let l = live.unwrap_or(&empty);
    let s = &l.settings;

    // the connector
    let width = ui.available_width();
    let h = (width * 0.37).clamp(200.0, 300.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, h), Sense::hover());
    let mut order: Vec<usize> = (0..l.pins.len()).collect();
    if mirror {
        order.reverse();
    }
    let limits = if live.is_some() {
        (s.threshold_amps, s.critical_amps, s.catastrophic_amps)
    } else {
        let d = Settings::default();
        (d.threshold_amps, d.critical_amps, d.catastrophic_amps)
    };
    let input = thermal::Input {
        pins: &l.pins,
        order,
        low: low_pins(&l.pins, s),
        limits,
        badge: if live.is_some() { badge(l) } else { ("OFFLINE".into(), Color32::from_gray(150)) },
    };
    thermal.show(ui, rect, &input);
    ui.painter().rect_stroke(rect, 8.0, Stroke::new(1.0_f32, t.border), egui::StrokeKind::Inside);
    ui.add_space(w::GAP);

    // the numbers
    let dash = "—";
    let have = !l.pins.is_empty();
    let hi = l.pins.iter().cloned().fold(None::<(String, f64)>, |m, p| match m {
        Some(m) if m.1 >= p.1 => Some(m),
        _ => Some(p),
    });
    let lo = l.pins.iter().cloned().fold(None::<(String, f64)>, |m, p| match m {
        Some(m) if m.1 <= p.1 => Some(m),
        _ => Some(p),
    });
    let low = low_pins(&l.pins, s);
    let lo_flag = lo.as_ref().is_some_and(|lo| l.pins.iter().position(|p| p.0 == lo.0).is_some_and(|i| low[i]));

    let max_tile = match &hi {
        Some((n, a)) => Tile::new("Max pin", format!("{a:.2} A")).color(amps_color(t, *a, s)).sub(n.clone()),
        None => Tile::new("Max pin", dash),
    };
    let min_tile = match &lo {
        Some((n, a)) => Tile::new("Min pin", format!("{a:.2} A"))
            .color(lo_flag.then_some(t.danger))
            .sub(if lo_flag { format!("{n} · low") } else { n.clone() })
            .sub_color(lo_flag.then_some(t.danger)),
        None => Tile::new("Min pin", dash),
    };
    let delta_tile = match (&hi, &lo) {
        (Some(h), Some(lw)) => {
            let d = h.1 - lw.1;
            let pct = if h.1 > 0.0 { d / h.1 * 100.0 } else { 0.0 };
            Tile::new("Delta", format!("{d:.2} A"))
                .color(l.imbalance_active.then_some(t.pending))
                .sub(format!("{pct:.0} % of max"))
        }
        _ => Tile::new("Delta", dash),
    };
    let amps_sum: f64 = l.pins.iter().map(|p| p.1).sum();
    let avg_v = l.volts.as_ref().filter(|v| !v.is_empty()).map(|v| v.iter().sum::<f64>() / v.len() as f64);
    let total_tile = if have {
        let (watts, approx) = match avg_v {
            Some(v) => (amps_sum * v, ""),
            None => (amps_sum * 12.0, "≈ "),
        };
        Tile::new("Total", format!("{approx}{watts:.0} W")).sub(format!("{amps_sum:.1} A"))
    } else {
        Tile::new("Total", dash)
    };
    w::tiles(ui, t, &[max_tile, min_tile, delta_tile, total_tile]);
    ui.add_space(w::GAP);

    let volts_tile = match (&l.volts, avg_v) {
        (Some(v), Some(avg)) => {
            let min = v.iter().cloned().fold(f64::MAX, f64::min);
            let max = v.iter().cloned().fold(f64::MIN, f64::max);
            let tile = Tile::new("Avg V", format!("{avg:.2} V"));
            if max - min >= 0.05 {
                tile.sub(format!("min {min:.2} V"))
            } else {
                tile.sub(format!("{} pins", v.len()))
            }
        }
        _ => Tile::new("Avg V", dash).sub(if have { "not reported" } else { "" }),
    };
    let (imb, sag) = if live.is_some() {
        (imbalance_tile(t, l), sag_tile(t, l))
    } else {
        (Tile::new("Imbalance", dash), Tile::new("Sag", dash))
    };
    w::tiles(ui, t, &[volts_tile, response_tile(t, l, live.is_some()), imb, sag]);
    ui.add_space(w::GAP);

    let then = if s.response_mode == crate::protocol::ResponseMode::Tiered {
        "limit GPU, then shut down"
    } else {
        "shut down"
    };
    let text = format!(
        "{} A for {} s  ·  {} A for {} s  ·  {} A at once  ·  {then}",
        s.threshold_amps, s.sustained_seconds_required, s.critical_amps, s.critical_seconds, s.catastrophic_amps
    );
    let edit = w::summary_line(ui, t, "Protection", &text);
    ui.add_space(w::GAP);

    history_chart(ui, t, l, chart);
    edit
}

fn response_tile(t: &Theme, l: &Live, have: bool) -> Tile {
    if !have {
        return Tile::new("Response", "—");
    }
    if l.engaged {
        let since = l.engaged_at.map(|a| w::mmss(w::now() - a)).unwrap_or_default();
        return Tile::new("Response", format!("Tier {} · {since}", l.engaged_tier.unwrap_or(1)))
            .color(Some(t.danger))
            .sub("GPU limited");
    }
    let chosen_tiered = l.settings.response_mode == ResponseMode::Tiered;
    let value = if l.effective_shutdown_only { "Shutdown only" } else { "Tiered" };
    let weakened = l.effective_shutdown_only && chosen_tiered;
    let sub = match l.mitigation.as_str() {
        "" => "limit: checking…".to_string(),
        "ready" => {
            if chosen_tiered {
                "GPU limit ready".into()
            } else {
                "no GPU limiting".into()
            }
        }
        why => format!("no limit: {why}"),
    };
    Tile::new("Response", value).color(weakened.then_some(t.pending)).sub(sub).sub_color(weakened.then_some(t.pending))
}

fn imbalance_tile(t: &Theme, l: &Live) -> Tile {
    let s = &l.settings;
    if !s.imbalance_enabled {
        return Tile::new("Imbalance", "Off").color(Some(t.muted()));
    }
    let on_trip = match s.imbalance_response {
        crate::protocol::ImbalanceResponse::Warn => "on trip: warn",
        crate::protocol::ImbalanceResponse::Act => "on trip: act",
    };
    match (l.imbalance_delta, l.imbalance_pct) {
        (Some(_), Some(pct)) if l.imbalance_active => {
            Tile::new("Imbalance", format!("Warning {pct:.0} %")).color(Some(t.pending)).sub(on_trip)
        }
        (Some(_), _) => Tile::new("Imbalance", "Balanced").sub(on_trip),
        _ => Tile::new("Imbalance", "—").sub("waiting for data"),
    }
}

fn sag_tile(t: &Theme, l: &Live) -> Tile {
    let mm = |d: f64| crate::protocol::sag_mm(d, l.card_length_mm);
    match l.sag_status {
        SagStatus::Disabled => Tile::new("Sag", "Off").color(Some(t.muted())),
        SagStatus::Unavailable => Tile::new("Sag", "n/a").color(Some(t.muted())).sub("no G-sensor"),
        SagStatus::Uncalibrated => Tile::new("Sag", "—").sub("not calibrated"),
        SagStatus::Starting => Tile::new("Sag", "—").sub("starting"),
        st => match l.sag_deg {
            Some(d) => {
                let warn = matches!(st, SagStatus::Warning | SagStatus::Serious);
                let tag = match st {
                    SagStatus::Warning => " · warning",
                    SagStatus::Serious => " · serious",
                    _ => "",
                };
                Tile::new("Sag", format!("{d:.1}°"))
                    .color(warn.then_some(if st == SagStatus::Serious { t.danger } else { t.pending }))
                    .sub(format!("{:.1} mm at the end{tag}", mm(d)))
            }
            None => Tile::new("Sag", "—").sub("measuring"),
        },
    }
}

fn history_chart(ui: &mut egui::Ui, t: &Theme, l: &Live, chart: Chart) {
    let width = ui.available_width();
    // what the window leaves, so the tab does not scroll at the default size
    let height = ui.available_height().clamp(80.0, 150.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let p = ui.painter_at(rect.expand(1.0));
    p.rect(rect, 8.0, t.surface, Stroke::new(1.0_f32, t.border), egui::StrokeKind::Inside);
    let minutes = period(*chart.minutes);
    let cap = w::paint_caption(&p, rect.min + Vec2::new(12.0, 10.0), Align2::LEFT_TOP, "Pin history", t.muted());
    #[cfg(test)]
    DRAWN.with(|d| *d.borrow_mut() = Drawn::default());

    // the period, after the caption: one click each
    let mut x = cap.max.x + 10.0;
    for m in PERIODS {
        let label = if m == 60 { "1h".to_string() } else { format!("{m}m") };
        let on = m == minutes;
        let color = if on { t.text } else { t.muted() };
        let galley = p.layout_no_wrap(label, theme::regular(11.5), color);
        let r = Rect::from_center_size(
            Pos2::new(x + galley.size().x / 2.0 + 6.0, cap.center().y),
            galley.size() + Vec2::new(12.0, 4.0),
        );
        let resp = ui.interact(r, ui.scope_id().with(("pin-period", m)), Sense::click());
        #[cfg(test)]
        DRAWN.with(|d| d.borrow_mut().buttons.push((m, r)));
        if on || resp.hovered() {
            let fill = if on { t.accent.gamma_multiply(0.25) } else { t.grid().gamma_multiply(0.5) };
            p.rect_filled(r, 5.0, fill);
        }
        p.galley(r.center() - galley.size() / 2.0, galley, color);
        if resp.on_hover_text(format!("Show the last {}", period_label(m))).clicked() {
            *chart.minutes = m;
        }
        x = r.max.x + 2.0;
    }

    let s = &l.settings;
    let thr =
        if l.pins.is_empty() && l.history.is_empty() { Settings::default().threshold_amps } else { s.threshold_amps };
    let now = w::now();
    let seconds = f64::from(minutes * 60);
    let pts = series(l, chart.trend, seconds, now);
    let top_pin = chart_peak(&pts);

    // legend, top right; the period's peak first, as the dot it is on the max line
    let mut x = rect.max.x - 12.0;
    let y = rect.min.y + 16.0;
    for (label, c) in [("min", t.blue), ("max", t.red)] {
        let r = p.text(Pos2::new(x, y), Align2::RIGHT_CENTER, label, theme::regular(11.5), t.muted());
        x = r.min.x - 6.0;
        p.line_segment([Pos2::new(x - 14.0, r.center().y), Pos2::new(x, r.center().y)], Stroke::new(2.0_f32, c));
        x -= 26.0;
    }
    if let Some((_, amps, pin, _)) = top_pin {
        let (text, color) = peak_legend(t, amps, pin, s);
        #[cfg(test)]
        DRAWN.with(|d| d.borrow_mut().legend = Some(text.clone()));
        let r = p.text(Pos2::new(x, y), Align2::RIGHT_CENTER, text, theme::semibold(11.5), color);
        p.circle(Pos2::new(r.min.x - 9.0, r.center().y), 3.5, t.red, Stroke::new(1.5_f32, t.surface));
    }
    let top = pts.iter().map(|p| p.1 * 1.1).fold(thr * 1.2, f64::max);
    let plot = Rect::from_min_max(rect.min + Vec2::new(40.0, 32.0), rect.max - Vec2::new(14.0, 22.0));
    let px = |ts: f64| plot.max.x - ((now - ts) / seconds) as f32 * plot.width();
    let py = |a: f64| plot.max.y - (a / top) as f32 * plot.height();

    for a in [0.0, thr / 2.0, thr] {
        p.text(
            Pos2::new(plot.min.x - 6.0, py(a)),
            Align2::RIGHT_CENTER,
            crate::config::g((a * 10.0).round() / 10.0),
            theme::regular(10.5),
            t.faint(),
        );
        if a > 0.0 && a < thr {
            p.line_segment(
                [Pos2::new(plot.min.x, py(a)), Pos2::new(plot.max.x, py(a))],
                Stroke::new(1.0_f32, t.grid().gamma_multiply(0.6)),
            );
        }
    }
    p.line_segment(
        [Pos2::new(plot.min.x, plot.max.y), Pos2::new(plot.max.x, plot.max.y)],
        Stroke::new(1.0_f32, t.grid()),
    );
    w::dashed_h(&p, plot.min.x, plot.max.x, py(thr), Stroke::new(1.0_f32, t.pending.gamma_multiply(0.8)));
    let step = tick_step(seconds);
    let n = (seconds / step).round() as u32;
    for k in 0..=n {
        let ago = f64::from(k) * step;
        let anchor = if k == 0 {
            Align2::RIGHT_TOP
        } else if k == n {
            Align2::LEFT_TOP
        } else {
            Align2::CENTER_TOP
        };
        p.text(Pos2::new(px(now - ago), plot.max.y + 5.0), anchor, tick_label(ago), theme::regular(10.5), t.faint());
    }
    if pts.len() < 2 {
        return;
    }
    for (pick_max, c) in [(true, t.red), (false, t.blue)] {
        let line: Vec<Pos2> =
            pts.iter().map(|&(ts, hi, _, lo)| Pos2::new(px(ts), py(if pick_max { hi } else { lo }))).collect();
        p.add(egui::Shape::line(line, Stroke::new(1.6_f32, c)));
    }

    // the highest current in the period: a dot on the max line (its value is in the legend)
    #[cfg(test)]
    DRAWN.with(|d| d.borrow_mut().plot = Some(plot));
    if let Some((ts, amps, _, _)) = top_pin {
        let at = Pos2::new(px(ts), py(amps));
        #[cfg(test)]
        DRAWN.with(|d| d.borrow_mut().peak_dot = Some(at));
        p.circle(at, 4.0, t.red, Stroke::new(1.5_f32, t.surface));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live_with(history: Vec<(f64, Vec<f64>)>) -> Live {
        Live { history, ..Default::default() }
    }

    #[test]
    fn a_short_period_draws_every_sample_with_its_busiest_pin() {
        let now = 1000.0;
        let l = live_with(vec![(900.0, vec![1.0, 2.0]), (950.0, vec![3.0, 9.0, 4.0]), (990.0, vec![5.0, 5.0])]);
        assert_eq!(series(&l, &[], 60.0, now), vec![(950.0, 9.0, 2, 3.0), (990.0, 5.0, 1, 5.0)]);
        assert_eq!(series(&l, &[], 300.0, now).len(), 3);
        let trend = [PinBucket { ts: 950.0, max_amps: 20.0, max_pin: 6, min_amps: 0.0 }];
        assert_eq!(series(&l, &trend, 300.0, now).len(), 3, "five minutes and less never use the buckets");
    }

    #[test]
    fn a_long_period_draws_the_buckets_or_the_samples_until_they_come() {
        let now = 10_000.0;
        let l = live_with(vec![(9_990.0, vec![5.0])]);
        assert_eq!(series(&l, &[], 3600.0, now), vec![(9_990.0, 5.0, 1, 5.0)], "no trend yet");
        let trend = [
            PinBucket { ts: 5_000.0, max_amps: 30.0, max_pin: 1, min_amps: 0.0 }, // over an hour ago
            PinBucket { ts: 9_000.0, max_amps: 11.0, max_pin: 4, min_amps: 2.0 },
            PinBucket { ts: 9_998.0, max_amps: 6.0, max_pin: 2, min_amps: 5.0 }, // still filling
        ];
        let pts = series(&l, &trend, 3600.0, now);
        assert_eq!(pts, vec![(9_002.5, 11.0, 4, 2.0), (10_000.0, 6.0, 2, 5.0)], "middle of the bucket, never past now");
        assert_eq!(peak(&pts), Some((9_002.5, 11.0, 4, 2.0)));
        assert_eq!(series(&l, &trend, 900.0, now).len(), 1);
    }

    #[test]
    fn the_peak_is_the_first_highest_and_none_without_samples() {
        assert_eq!(peak(&[]), None);
        let pts = [(1.0, 9.0, 1, 0.0), (2.0, 10.5, 3, 0.0), (3.0, 10.5, 5, 0.0)];
        assert_eq!(peak(&pts), Some((2.0, 10.5, 3, 0.0)));
    }

    #[test]
    fn the_period_falls_back_to_five_minutes_and_its_ticks_fit_it() {
        assert_eq!(period(15), 15);
        assert_eq!(period(0), FINE_MINUTES);
        assert_eq!(period(7), FINE_MINUTES, "an edited ui.json");
        for m in PERIODS {
            let seconds = f64::from(m * 60);
            let n = seconds / tick_step(seconds);
            assert!((3.0..=6.0).contains(&n) && n.fract() == 0.0, "{m} min: {n} ticks");
        }
        let labels: Vec<String> = [0.0, 15.0, 60.0, 600.0, 3600.0].into_iter().map(tick_label).collect();
        assert_eq!(labels, ["now", "-15s", "-1m", "-10m", "-1h"]);
        assert_eq!(period_label(60), "1 h");
        assert_eq!(period_label(15), "15 min");
    }

    #[test]
    fn the_peak_is_marked_only_on_a_line_and_above_zero() {
        assert_eq!(chart_peak(&[(1.0, 9.0, 1, 0.0)]), None, "one point: no line to put it on");
        assert_eq!(chart_peak(&[(1.0, 0.0, 1, 0.0), (2.0, 0.0, 2, 0.0)]), None, "an idle card");
        assert_eq!(chart_peak(&[(1.0, 0.2, 1, 0.0), (2.0, 0.0, 2, 0.0)]), Some((1.0, 0.2, 1, 0.0)));
    }

    #[test]
    fn the_peak_legend_names_value_and_pin_in_the_tier_colour() {
        let t = theme::preset("dark");
        let s = Settings::default();
        assert_eq!(peak_legend(&t, 7.04, 2, &s), ("peak 7.0 A · Pin2".to_string(), t.text), "below tier 1");
        assert_eq!(peak_legend(&t, s.threshold_amps, 6, &s).1, t.pending, "at tier 1: amber");
        assert_eq!(
            peak_legend(&t, s.critical_amps + 0.5, 3, &s),
            (format!("peak {:.1} A · Pin3", s.critical_amps + 0.5), t.danger)
        );
    }
}
