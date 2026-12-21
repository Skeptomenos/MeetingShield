//! A single wall-clock sample drives both the hand and the digits.
use super::{clock_time, countdown, hex, meeting_duration, theme};
use crate::state::{Event, State};
use chrono::{DateTime, Local};
use rune::{Color, El, LineCap, Path, Shape, TextStyle, col, text};
use std::f32::consts::{FRAC_PI_2, TAU};

fn dial(d: f32, fraction: f32, dark: bool, mint: bool) -> Shape {
    let c = d * 0.5;
    let center = [c, c];
    let scale = d / 240.;
    let r = 105.6 * scale;
    let warm = hex(
        match (dark, mint) {
            (true, true) => "#83ead7",
            (false, true) => "#16695f",
            (true, false) => "#ffac74",
            (false, false) => "#ae4415",
        },
        Color::WHITE,
    );
    let tick = if mint {
        hex(if dark { "#cdfff6" } else { "#164d47" }, warm)
    } else {
        hex(if dark { "#ffdeb8" } else { "#6e331c" }, warm)
    };
    let point = |angle: f32, radius: f32| [c + radius * angle.sin(), c - radius * angle.cos()];
    let ring = Path::arc(center, r, -FRAC_PI_2, TAU - FRAC_PI_2);
    let mut shape = Shape::new();
    shape = shape.stroke_path(&ring, 2.4 * scale, LineCap::Butt, warm.alpha(0.14));
    if d >= 200. {
        let rim = Path::arc(center, 117.6 * scale, -FRAC_PI_2, TAU - FRAC_PI_2);
        shape = shape.stroke_path(&rim, 0.4 * scale, LineCap::Butt, tick.alpha(0.16));
    }
    let count = if d < 145. { 60 } else { 120 };
    for i in 0..count {
        let angle = TAU * i as f32 / count as f32;
        let major = i % (count / 12) == 0;
        let length = if major {
            9.
        } else if i % 2 == 0 {
            5.
        } else {
            3.
        };
        shape = shape.line(
            point(angle, 97.6 * scale),
            point(angle, (97.6 - length) * scale),
            if major { 1.2 * scale } else { 0.6 * scale },
            LineCap::Butt,
            tick.alpha(if major { 1. } else { 0.44 }),
        );
    }
    let angle = TAU * fraction;
    if angle > 0. {
        let arc = Path::arc(center, r, -FRAC_PI_2, angle - FRAC_PI_2);
        for (width, alpha) in [
            (22., 0.01),
            (19., 0.015),
            (16., 0.02),
            (14., 0.035),
            (12., 0.04),
            (10., 0.055),
            (8., 0.07),
            (6., 0.085),
            (4., 0.12),
            (2.9, 1.),
        ] {
            shape = shape.stroke_path(&arc, width * scale, LineCap::Round, warm.alpha(alpha));
        }
    }
    let [x, y] = point(angle, r);
    for (radius, alpha) in [(13., 0.06), (9.6, 0.2), (4.2, 1.)] {
        let a = radius * scale;
        shape = shape.rounded_rect([x - a, y - a, 2. * a, 2. * a], a, tick.alpha(alpha));
    }
    shape
}

pub fn orbit(state: &State, event: &Event, diameter: f32, mint: bool) -> El {
    face(
        state,
        event.start,
        event.end,
        diameter,
        "agenda-countdown",
        mint,
    )
}

pub fn orbit_times(
    state: &State,
    start: DateTime<Local>,
    end: DateTime<Local>,
    d: f32,
    key: &str,
) -> El {
    face(
        state,
        start,
        end,
        d,
        key,
        key == "alert-countdown" && state.alert.selected % 2 == 1,
    )
}

fn face(
    state: &State,
    start: DateTime<Local>,
    end: DateTime<Local>,
    d: f32,
    key: &str,
    mint: bool,
) -> El {
    let t = theme(state);
    let delta = start - state.now;
    let (label, digits) = if state.now > start {
        (
            if state.now < end {
                "Läuft seit"
            } else {
                "Seit Beginn"
            },
            meeting_duration(-delta),
        )
    } else {
        (
            if start > state.now {
                "Beginnt in"
            } else {
                "Beginn"
            },
            countdown(start, state.now),
        )
    };
    // Keep progress independent of the whole-minute label.
    let fraction = (delta.num_milliseconds() as f32 / 300_000.).clamp(0., 1.);
    let display = if d < 240. {
        digits.replace("Std. ", "Std.\n")
    } else {
        digits.clone()
    };
    let longest = display.lines().map(str::len).max().unwrap_or(1);
    let size = (d * 0.23).min(d * 1.28 / longest as f32);
    let small = (d * 0.04).clamp(11., 18.);
    let hue = if mint { t.success } else { t.accent };
    let mut face = col()
        .key("orbit")
        .size(d, d)
        .center()
        .gap(0.)
        .radial_gradient(
            [0.5, 0.5],
            d * 0.5,
            [
                (0., hue.alpha(0.)),
                (0.64, hue.alpha(0.)),
                (0.88, hue.alpha(0.085)),
                (1., hue.alpha(0.)),
            ],
        )
        .shape(dial(d, fraction, t.dark, mint));
    if d >= 132. {
        face = face.child(
            text(label)
                .key("orbit-phase")
                .font(TextStyle::new(small, 400.))
                .color(hue),
        );
    }
    face = face.child(
        text(display)
            .key(key)
            .a11y_value(digits)
            .align(rune::Align::Center)
            .font(TextStyle::new(size, 350.).tracking(-size * 0.045))
            .color(t.text),
    );
    if d >= 152. {
        face = face.child(
            text(format!("{} – {}", clock_time(start), clock_time(end)))
                .key("orbit-time-range")
                .font(TextStyle::new(small, 400.))
                .color(t.text2),
        );
    }
    face
}
