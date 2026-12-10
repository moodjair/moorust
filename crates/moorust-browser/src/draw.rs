//! The little pictures of the browser's bar, drawn from shapes.

use moorust_desk::canvas::{mix, Canvas};

/// Fill a polygon (points in pixels), edges smoothed by sampling each pixel four times.
pub fn poly(c: &mut Canvas, pts: &[(f32, f32)], colour: u32) {
    if pts.len() < 3 {
        return;
    }
    let top = pts.iter().map(|p| p.1).fold(f32::MAX, f32::min).floor() as i32;
    let bottom = pts.iter().map(|p| p.1).fold(f32::MIN, f32::max).ceil() as i32;
    let left = pts.iter().map(|p| p.0).fold(f32::MAX, f32::min).floor() as i32;
    let right = pts.iter().map(|p| p.0).fold(f32::MIN, f32::max).ceil() as i32;
    let inside = |x: f32, y: f32| {
        let mut odd = false;
        let mut j = pts.len() - 1;
        for i in 0..pts.len() {
            let (a, b) = (pts[i], pts[j]);
            if (a.1 > y) != (b.1 > y) && x < (b.0 - a.0) * (y - a.1) / (b.1 - a.1) + a.0 {
                odd = !odd;
            }
            j = i;
        }
        odd
    };
    for y in top.max(0)..bottom.min(c.h) {
        for x in left.max(0)..right.min(c.w) {
            let hits = [(0.25, 0.25), (0.75, 0.25), (0.25, 0.75), (0.75, 0.75)].iter().filter(|(dx, dy)| inside(x as f32 + dx, y as f32 + dy)).count() as u32;
            if hits > 0 {
                let at = (y * c.w + x) as usize;
                c.px[at] = mix(c.px[at], colour, hits * 255 / 4);
            }
        }
    }
}

/// A straight stroke `width` wide.
pub fn line(c: &mut Canvas, a: (f32, f32), b: (f32, f32), width: f32, colour: u32) {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = (dx * dx + dy * dy).sqrt().max(0.001);
    let (nx, ny) = (-dy / len * width / 2.0, dx / len * width / 2.0);
    poly(c, &[(a.0 + nx, a.1 + ny), (b.0 + nx, b.1 + ny), (b.0 - nx, b.1 - ny), (a.0 - nx, a.1 - ny)], colour);
}

/// A ring: a circle `r` across with a hole, from angle `from` to `to` (radians, 0 = right,
/// clockwise on screen).
pub fn arc(c: &mut Canvas, cx: f32, cy: f32, r: f32, width: f32, from: f32, to: f32, colour: u32) {
    let steps = 24;
    let mut pts = Vec::with_capacity(2 * steps + 2);
    for k in 0..=steps {
        let t = from + (to - from) * k as f32 / steps as f32;
        pts.push((cx + r * t.cos(), cy + r * t.sin()));
    }
    for k in (0..=steps).rev() {
        let t = from + (to - from) * k as f32 / steps as f32;
        pts.push((cx + (r - width) * t.cos(), cy + (r - width) * t.sin()));
    }
    poly(c, &pts, colour);
}

/// The pictures, each in a 16 by 16 box with its top left corner at (x, y).
pub fn icon(c: &mut Canvas, name: &str, x: i32, y: i32, colour: u32) {
    let (x, y) = (x as f32, y as f32);
    let p = |a: f32, b: f32| (x + a, y + b);
    match name {
        "back" | "forward" => {
            let f = |a: f32| if name == "back" { a } else { 16.0 - a };
            line(c, p(f(2.5), 8.0), p(f(14.0), 8.0), 2.0, colour);
            line(c, p(f(2.0), 8.0), p(f(8.0), 2.5), 2.0, colour);
            line(c, p(f(2.0), 8.0), p(f(8.0), 13.5), 2.0, colour);
        }
        "reload" => {
            arc(c, x + 8.0, y + 8.0, 6.5, 2.0, 0.4, 5.6, colour);
            poly(c, &[p(15.5, 1.5), p(15.5, 7.5), p(9.5, 7.5)], colour);
        }
        "stop" | "close" => {
            let m = if name == "close" { 3.5 } else { 2.5 };
            line(c, p(m, m), p(16.0 - m, 16.0 - m), 2.0, colour);
            line(c, p(16.0 - m, m), p(m, 16.0 - m), 2.0, colour);
        }
        "home" => {
            poly(c, &[p(8.0, 1.5), p(15.5, 8.0), p(13.5, 8.0), p(13.5, 14.5), p(9.8, 14.5), p(9.8, 10.0), p(6.2, 10.0), p(6.2, 14.5), p(2.5, 14.5), p(2.5, 8.0), p(0.5, 8.0)], colour);
        }
        "star" | "star-on" => {
            let mut pts = Vec::new();
            for k in 0..10 {
                let r = if k % 2 == 0 { 7.5 } else { 3.2 };
                let t = -std::f32::consts::FRAC_PI_2 + k as f32 * std::f32::consts::PI / 5.0;
                pts.push((x + 8.0 + r * t.cos(), y + 8.5 + r * t.sin()));
            }
            poly(c, &pts, colour);
            if name == "star" {
                let mut inner = Vec::new();
                for k in 0..10 {
                    let r = if k % 2 == 0 { 5.0 } else { 2.0 };
                    let t = -std::f32::consts::FRAC_PI_2 + k as f32 * std::f32::consts::PI / 5.0;
                    inner.push((x + 8.0 + r * t.cos(), y + 8.7 + r * t.sin()));
                }
                poly(c, &inner, 0x2a2a2a);
            }
        }
        "lock" => {
            arc(c, x + 8.0, y + 6.5, 4.0, 1.6, std::f32::consts::PI, 2.0 * std::f32::consts::PI, colour);
            line(c, p(4.8, 6.5), p(4.8, 8.0), 1.6, colour);
            line(c, p(11.2, 6.5), p(11.2, 8.0), 1.6, colour);
            poly(c, &[p(3.0, 7.5), p(13.0, 7.5), p(13.0, 14.5), p(3.0, 14.5)], colour);
        }
        "info" => {
            arc(c, x + 8.0, y + 8.0, 7.0, 1.5, 0.0, 6.3, colour);
            poly(c, &[p(7.2, 7.0), p(8.8, 7.0), p(8.8, 12.0), p(7.2, 12.0)], colour);
            poly(c, &[p(7.2, 4.0), p(8.8, 4.0), p(8.8, 5.6), p(7.2, 5.6)], colour);
        }
        "dots" => {
            for k in 0..3 {
                c.circle(x as i32 + 8, y as i32 + 3 + k * 5, 2, colour);
            }
        }
        "download" => {
            line(c, p(8.0, 1.5), p(8.0, 10.5), 2.0, colour);
            poly(c, &[p(3.5, 7.0), p(12.5, 7.0), p(8.0, 12.0)], colour);
            line(c, p(2.0, 14.5), p(14.0, 14.5), 2.0, colour);
        }
        "search" => {
            arc(c, x + 6.5, y + 6.5, 5.5, 1.8, 0.0, 6.3, colour);
            line(c, p(10.5, 10.5), p(15.0, 15.0), 2.2, colour);
        }
        "clock" => {
            arc(c, x + 8.0, y + 8.0, 7.0, 1.5, 0.0, 6.3, colour);
            line(c, p(8.0, 3.5), p(8.0, 8.5), 1.5, colour);
            line(c, p(8.0, 8.0), p(11.5, 10.0), 1.5, colour);
        }
        "globe" => {
            arc(c, x + 8.0, y + 8.0, 7.0, 1.4, 0.0, 6.3, colour);
            line(c, p(1.5, 8.0), p(14.5, 8.0), 1.2, colour);
            for side in [-1.0f32, 1.0] {
                let mut pts = Vec::new();
                for k in 0..=12 {
                    let t = -std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * k as f32 / 12.0;
                    pts.push((x + 8.0 + side * 3.2 * t.cos(), y + 8.0 + 7.0 * t.sin()));
                }
                for w in pts.windows(2) {
                    line(c, w[0], w[1], 1.2, colour);
                }
            }
        }
        "plus" => {
            line(c, p(8.0, 2.5), p(8.0, 13.5), 2.0, colour);
            line(c, p(2.5, 8.0), p(13.5, 8.0), 2.0, colour);
        }
        "minus" => line(c, p(2.5, 8.0), p(13.5, 8.0), 2.0, colour),
        "up" | "down" => {
            let f = |b: f32| if name == "up" { b } else { 16.0 - b };
            line(c, p(3.0, f(11.0)), p(8.0, f(5.5)), 2.0, colour);
            line(c, p(13.0, f(11.0)), p(8.0, f(5.5)), 2.0, colour);
        }
        "file" => {
            poly(c, &[p(3.0, 1.0), p(10.0, 1.0), p(13.5, 4.5), p(13.5, 15.0), p(3.0, 15.0)], colour);
            poly(c, &[p(10.0, 1.0), p(13.5, 4.5), p(10.0, 4.5)], 0x2a2a2a);
        }
        _ => {}
    }
}

/// A spinner for a loading tab: a turning arc, `phase` counting up.
pub fn spinner(c: &mut Canvas, x: i32, y: i32, phase: u32, colour: u32) {
    let start = phase as f32 * 0.6;
    arc(c, x as f32 + 8.0, y as f32 + 8.0, 7.0, 2.0, start, start + 4.2, colour);
}
