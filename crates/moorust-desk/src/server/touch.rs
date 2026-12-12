//! Window edges and finger gestures: the pure part, kept apart so it can be tested.

use std::time::Instant;

use wayland_protocols::wp::cursor_shape::v1::server::wp_cursor_shape_device_v1::Shape;

/// Sides of a window, as bits: a corner is two of them. The same bits as xdg_toplevel's
/// resize edges, so an application's own request can be used as it is.
pub const TOP: u8 = 1;
pub const BOTTOM: u8 = 2;
pub const LEFT: u8 = 4;
pub const RIGHT: u8 = 8;

/// How far from the border an edge can be taken, for a mouse and for a finger.
pub const BAND: i32 = 8;
pub const TOUCH_BAND: i32 = 16;
/// The bottom corners reach this far into the window, as the old corner grip did.
const CORNER: i32 = 14;
/// A finger that moved less than this is still tapping.
pub const SLOP: i32 = 10;
/// Held this long without moving, a touch is a right click.
pub const LONG_MS: u128 = 600;
/// Finger travel that makes one wheel step (about three lines in the applications).
pub const STEP: i32 = 40;

/// A window as drawn: x, y, width, height, with the title bar the top `title` pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub title: i32,
}

impl Frame {
    pub fn has(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

/// The edges a point would take hold of: 0 for none. The band lies mostly outside the
/// border; inside, it is thinner (applications keep their scroll bars), and at the title
/// bar there is none inside, so dragging the title and its buttons stay as they are.
pub fn edge_at(px: i32, py: i32, f: Frame, band: i32) -> u8 {
    let (l, t, r, b) = (f.x, f.y, f.x + f.w, f.y + f.h);
    if px < l - band || px >= r + band || py < t - band || py >= b + band {
        return 0;
    }
    let inner = band / 2;
    let side_inner = if py < t + f.title { 0 } else { inner };
    let reach = band.max(CORNER);
    let mut e = 0;
    if px < l + side_inner {
        e |= LEFT;
    }
    if px >= r - side_inner {
        e |= RIGHT;
    }
    if py < t {
        e |= TOP;
    }
    if py >= b - inner {
        e |= BOTTOM;
    }
    // The bottom corners: a square inside the window too.
    if px < l + reach && py >= b - reach && py >= t + f.title {
        e |= LEFT | BOTTOM;
    }
    if px >= r - reach && py >= b - reach && py >= t + f.title {
        e |= RIGHT | BOTTOM;
    }
    // Near an end of a side, the side becomes the corner: easier to hit.
    if e & (LEFT | RIGHT) != 0 && py < t + reach.min(f.title) {
        e |= TOP;
    }
    if e & (TOP | BOTTOM) != 0 {
        if px < l + reach {
            e |= LEFT;
        }
        if px >= r - reach {
            e |= RIGHT;
        }
    }
    e
}

/// The size to ask for, resizing from `edges` a window that had the content rectangle
/// `start` (x, y, w, h), when the pointer has moved by (dx, dy). The title bar stays below
/// `top`; the height stays under `max_h`. In steps of 8, so the application is not flooded.
pub fn resized(edges: u8, start: (i32, i32, i32, i32), dx: i32, dy: i32, min: (i32, i32), max_h: i32, top: i32) -> (i32, i32) {
    let (_, y, mut w, mut h) = start;
    if edges & (LEFT | RIGHT) != 0 {
        w = if edges & LEFT != 0 { w - dx } else { w + dx };
        w = w.max(min.0) / 8 * 8;
    }
    if edges & (TOP | BOTTOM) != 0 {
        let most = if edges & TOP != 0 { max_h.min(y + h - top) } else { max_h };
        h = if edges & TOP != 0 { h - dy } else { h + dy };
        h = h.clamp(min.1, most.max(min.1)) / 8 * 8;
    }
    (w, h)
}

/// The content size to ask for when an application opens (or restores) wider or taller than
/// the room there is: `avail` is the size of the content area (the screen less the panel
/// and the title bar). `None` when it fits.
pub fn fit(size: (i32, i32), avail: (i32, i32)) -> Option<(i32, i32)> {
    let (w, h) = (size.0.min(avail.0.max(1)), size.1.min(avail.1.max(1)));
    ((w, h) != size).then_some((w, h))
}

/// A window's place with its whole width and height on the screen where it fits, else
/// with its top left corner on the screen: so the right edge is never out of reach.
/// `size` is the content size, `screen` the full screen, `bar` the title bar's height and
/// `panel` the panel's.
pub fn placed(at: (i32, i32), size: (i32, i32), screen: (i32, i32), bar: i32, panel: i32) -> (i32, i32) {
    let x = at.0.clamp(0, (screen.0 - size.0).max(0));
    let y = at.1.clamp(bar, (screen.1 - panel - size.1).max(bar));
    (x, y)
}

/// Where a window resized from `edges` goes once it has the size `now`: the opposite
/// edges stay where they were.
pub fn anchored(edges: u8, start: (i32, i32, i32, i32), now: (i32, i32)) -> (i32, i32) {
    let (x, y, w, h) = start;
    (if edges & LEFT != 0 { x + w - now.0 } else { x }, if edges & TOP != 0 { y + h - now.1 } else { y })
}

/// The cursor for resizing from some edges.
pub fn shape(edges: u8) -> Shape {
    match edges {
        e if e == LEFT | TOP || e == RIGHT | BOTTOM => Shape::NwseResize,
        e if e == RIGHT | TOP || e == LEFT | BOTTOM => Shape::NeswResize,
        e if e & (TOP | BOTTOM) != 0 => Shape::NsResize,
        _ => Shape::EwResize,
    }
}

/// What a finger on a window's contents turned out to mean.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Gesture {
    /// Not known yet: a release now is a tap (a click).
    Pending,
    /// Moved up or down: it scrolls.
    Scroll,
    /// Moved sideways: a press and a drag, as with a mouse.
    Drag,
    /// Held still: a right click.
    Long,
}

/// Decide, from how far the finger moved since it went down and for how long.
pub fn classify(dx: i32, dy: i32, held_ms: u128) -> Gesture {
    if dy.abs() > SLOP && dy.abs() >= dx.abs() {
        Gesture::Scroll
    } else if dx.abs() > SLOP {
        Gesture::Drag
    } else if held_ms >= LONG_MS {
        Gesture::Long
    } else {
        Gesture::Pending
    }
}

/// Whole wheel steps in a finger travel, and the rest kept for later. A finger going
/// down pulls the page down, which shows what is above: the wheel turned up.
pub fn wheel_steps(travel: i32) -> (i32, i32) {
    let steps = travel / STEP;
    (-steps, travel - steps * STEP)
}

/// A finger down on a window's contents (or the desktop), not decided yet.
pub struct Press {
    pub at: (i32, i32),
    pub when: Instant,
    pub gesture: Gesture,
    /// For scrolling: where the finger was last, and travel not yet turned into steps.
    pub last: i32,
    pub travel: i32,
}

impl Press {
    pub fn new(at: (i32, i32)) -> Press {
        Press { at, when: Instant::now(), gesture: Gesture::Pending, last: at.1, travel: 0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const F: Frame = Frame { x: 100, y: 100, w: 400, h: 300, title: 26 };

    #[test]
    fn a_wide_window_is_cut_down_to_the_room() {
        assert_eq!(fit((1200, 700), (1024, 708)), Some((1024, 700)));
        assert_eq!(fit((1500, 900), (1024, 708)), Some((1024, 708)));
        assert_eq!(fit((800, 600), (1024, 708)), None);
        assert_eq!(fit((1024, 708), (1024, 708)), None);
    }

    #[test]
    fn a_window_is_kept_where_all_of_it_shows() {
        // 1200 wide at x=60 on a 1024 screen: pushed left until the right edge shows.
        assert_eq!(placed((60, 60), (1000, 500), (1024, 768), 26, 34), (24, 60));
        // Too wide even then: the left edge (and the title bar's buttons) stay reachable.
        assert_eq!(placed((60, 60), (1200, 500), (1024, 768), 26, 34), (0, 60));
        // Tall: the title bar stays below the top of the screen.
        assert_eq!(placed((60, 5), (500, 900), (1024, 768), 26, 34), (60, 26));
        assert_eq!(placed((60, 400), (500, 600), (1024, 768), 26, 34), (60, 134));
    }

    #[test]
    fn edges_and_corners() {
        // Outside, just past each side.
        assert_eq!(edge_at(95, 250, F, BAND), LEFT);
        assert_eq!(edge_at(505, 250, F, BAND), RIGHT);
        assert_eq!(edge_at(300, 405, F, BAND), BOTTOM);
        assert_eq!(edge_at(300, 95, F, BAND), TOP);
        // A little inside the contents too.
        assert_eq!(edge_at(102, 250, F, BAND), LEFT);
        assert_eq!(edge_at(497, 250, F, BAND), RIGHT);
        assert_eq!(edge_at(300, 397, F, BAND), BOTTOM);
        // Corners.
        assert_eq!(edge_at(95, 405, F, BAND), LEFT | BOTTOM);
        assert_eq!(edge_at(505, 405, F, BAND), RIGHT | BOTTOM);
        assert_eq!(edge_at(95, 95, F, BAND), LEFT | TOP);
        assert_eq!(edge_at(505, 95, F, BAND), RIGHT | TOP);
        // The old grip: 14 pixels into the bottom right corner.
        assert_eq!(edge_at(488, 388, F, BAND), RIGHT | BOTTOM);
        assert_eq!(edge_at(110, 390, F, BAND), LEFT | BOTTOM);
        // Near a corner along a side is the corner.
        assert_eq!(edge_at(495, 390, F, BAND), RIGHT | BOTTOM);
        assert_eq!(edge_at(490, 95, F, BAND), RIGHT | TOP);
        // Far from everything.
        assert_eq!(edge_at(300, 250, F, BAND), 0);
        assert_eq!(edge_at(50, 250, F, BAND), 0);
        assert_eq!(edge_at(300, 420, F, BAND), 0);
    }

    #[test]
    fn the_title_bar_is_left_alone() {
        // Inside the title bar: no edge, even at the close button by the right border.
        for x in [100, 103, 300, 490, 499] {
            for y in [100, 105, 125] {
                assert_eq!(edge_at(x, y, F, BAND), 0, "{} {}", x, y);
                assert_eq!(edge_at(x, y, F, TOUCH_BAND), 0, "{} {}", x, y);
            }
        }
        // Beside it, outside, the sides still work; at the very top they are corners.
        assert_eq!(edge_at(96, 120, F, BAND), LEFT);
        assert_eq!(edge_at(503, 125, F, BAND), RIGHT);
        assert_eq!(edge_at(96, 105, F, BAND), LEFT | TOP);
    }

    #[test]
    fn a_finger_gets_a_wider_band() {
        assert_eq!(edge_at(88, 250, F, BAND), 0);
        assert_eq!(edge_at(88, 250, F, TOUCH_BAND), LEFT);
        assert_eq!(edge_at(106, 250, F, BAND), 0);
        assert_eq!(edge_at(106, 250, F, TOUCH_BAND), LEFT);
        assert_eq!(edge_at(300, 412, F, TOUCH_BAND), BOTTOM);
    }

    #[test]
    fn resizing_from_each_side() {
        let start = (100, 126, 400, 280);
        let r = |e, dx, dy| resized(e, start, dx, dy, (360, 200), 700, 26);
        assert_eq!(r(RIGHT, 40, 33), (440, 280));
        assert_eq!(r(BOTTOM, 33, 40), (400, 320));
        assert_eq!(r(RIGHT | BOTTOM, 40, 40), (440, 320));
        assert_eq!(r(LEFT, -40, 0), (440, 280));
        assert_eq!(r(LEFT, 40, 0), (360, 280));
        assert_eq!(r(TOP, 0, -40), (400, 320));
        assert_eq!(r(LEFT | TOP, -16, -16), (416, 296));
        assert_eq!(r(RIGHT | TOP, 16, 16), (416, 264));
        assert_eq!(r(LEFT | BOTTOM, 16, 16), (384, 296));
        // Not smaller than the least size, from either side.
        assert_eq!(r(LEFT, 300, 0), (360, 280));
        assert_eq!(r(TOP, 0, 300), (400, 200));
        // The title bar stays on the screen: the top goes up to y = 26 at most.
        assert_eq!(r(TOP, 0, -500), (400, 376));
        // And no taller than the screen allows.
        assert_eq!(r(BOTTOM, 0, 1000), (400, 696));
    }

    #[test]
    fn the_opposite_edge_stays_put() {
        let start = (100, 126, 400, 280);
        assert_eq!(anchored(LEFT, start, (440, 280)), (60, 126));
        assert_eq!(anchored(TOP, start, (400, 320)), (100, 86));
        assert_eq!(anchored(LEFT | TOP, start, (360, 200)), (140, 206));
        assert_eq!(anchored(RIGHT | BOTTOM, start, (500, 500)), (100, 126));
        // Whatever size the application settles on, the right edge is where it was.
        let (x, _) = anchored(LEFT, start, (452, 280));
        assert_eq!(x + 452, 500);
    }

    #[test]
    fn cursors() {
        assert_eq!(shape(LEFT), Shape::EwResize);
        assert_eq!(shape(BOTTOM), Shape::NsResize);
        assert_eq!(shape(RIGHT | BOTTOM), Shape::NwseResize);
        assert_eq!(shape(LEFT | BOTTOM), Shape::NeswResize);
    }

    #[test]
    fn tap_scroll_drag_and_long_press() {
        assert_eq!(classify(0, 0, 50), Gesture::Pending);
        assert_eq!(classify(4, -6, 300), Gesture::Pending);
        assert_eq!(classify(2, 30, 100), Gesture::Scroll);
        assert_eq!(classify(-3, -11, 100), Gesture::Scroll);
        assert_eq!(classify(30, 5, 100), Gesture::Drag);
        assert_eq!(classify(30, 20, 100), Gesture::Drag);
        assert_eq!(classify(3, 3, 600), Gesture::Long);
        // Moving wins over time: a slow swipe still scrolls.
        assert_eq!(classify(0, 50, 900), Gesture::Scroll);
    }

    #[test]
    fn finger_travel_turns_into_wheel_steps() {
        assert_eq!(wheel_steps(10), (0, 10));
        assert_eq!(wheel_steps(85), (-2, 5));
        assert_eq!(wheel_steps(-45), (1, -5));
    }
}
