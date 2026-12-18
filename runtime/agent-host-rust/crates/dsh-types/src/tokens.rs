mod color;
mod glass;
mod palette;
pub mod typography;
pub use color::*;
pub use glass::*;
pub use palette::*;

pub const DEFAULT_WINDOW: (f64, f64) = (1180., 760.);
pub const MIN_WINDOW: (f64, f64) = (880., 600.);
pub const TITLE_BAR_HEIGHT: f64 = 40.;
pub const FOLD_KEY_X: f64 = 34.;
pub const SYSTEM_BUTTON: (f64, f64) = (46., TITLE_BAR_HEIGHT);
pub const CLOSE_HOVER: u32 = 0xE81123;
pub const CLOSE_PRESSED: u32 = 0xC42B1C;
pub const SIDEBAR_DEFAULT: f64 = 284.;
pub const SIDEBAR_MIN: f64 = 232.;
pub const SIDEBAR_MAX: f64 = 400.;
pub const SIDEBAR_FOLDED: f64 = 68.;
pub const NAV_ROW_HEIGHT: f64 = 36.;
pub const NAV_ROW_STEP: f64 = NAV_ROW_HEIGHT + 2.;
pub const CHAT_MIN: f64 = 480.;
pub const PANEL_MIN: f64 = 320.;
pub const RADII: [f64; 5] = [6., 10., 14., 20., 28.];
pub const SPACING: [f64; 8] = [2., 4., 8., 12., 16., 20., 24., 32.];
pub const READING_WIDTH: f64 = 720.;
pub const FLOAT_INSET: f64 = 12.;
pub const FLOATING_WIDTH: f64 = READING_WIDTH - 2. * FLOAT_INSET;

pub fn search_box_width(window_w: f64) -> f64 {
    (window_w * 0.32).clamp(220., 380.)
}
pub fn sidebar_width(open_w: f64, f: f64) -> f64 {
    open_w + (SIDEBAR_FOLDED - open_w) * f
}
pub fn sidebar_label_alpha(f: f64) -> f64 {
    (1. - 1.8 * f).clamp(0., 1.)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThreeColumnLayout {
    pub chat_width: f64,
    pub detail_width: f64,
    pub detail_available: bool,
}
pub fn compute_three_column_layout(
    available_after_sidebar: f64,
    has_detail: bool,
    detail_enabled: bool,
) -> ThreeColumnLayout {
    let a = available_after_sidebar;
    let ideal = ((0.3 * a / 4.).round() * 4.).clamp(360., 420.);
    let panel = ideal.min(a - CHAT_MIN);
    let detail_available = has_detail && panel >= PANEL_MIN;
    let detail_width = if detail_available && detail_enabled {
        panel
    } else {
        0.
    };
    ThreeColumnLayout {
        chat_width: a - detail_width,
        detail_width,
        detail_available,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Clockwise, closed outline. Each quadrant follows x^4 + y^4 = r^4;
/// curvature tends to zero at the join with the straight edge.
pub fn squircle_points(rect: Rect, radius: f64, segments: usize) -> Vec<Point> {
    assert!(segments > 0);
    let Rect {
        x,
        y,
        width: w,
        height: h,
    } = rect;
    let r = radius.clamp(0., w.min(h) * 0.5);
    let mut points = Vec::with_capacity(4 * (segments + 1) + 1);
    for (q, (cx, cy)) in [
        (x + w - r, y + r),
        (x + w - r, y + h - r),
        (x + r, y + h - r),
        (x + r, y + r),
    ]
    .into_iter()
    .enumerate()
    {
        for i in 0..=segments {
            let t = i as f64 / segments as f64;
            // Radial projection avoids the axis singularity of sqrt(sin(theta)).
            let scale = r / (t.powi(4) + (1. - t).powi(4)).sqrt().sqrt();
            let (a, b) = (t * scale, (1. - t) * scale);
            let (dx, dy) = match q {
                0 => (a, -b),
                1 => (b, a),
                2 => (-a, b),
                _ => (-b, -a),
            };
            let p = Point {
                x: cx + dx,
                y: cy + dy,
            };
            if points.last() != Some(&p) {
                points.push(p);
            }
        }
    }
    if points.first() != points.last() {
        points.push(points[0]);
    }
    points
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn desktop_columns() {
        for (w, chat, detail) in [
            (880., 596., 0.),
            (1085., 480., 321.),
            (1180., 536., 360.),
            (1440., 796., 360.),
            (1920., 1216., 420.),
        ] {
            let l = compute_three_column_layout(w - SIDEBAR_DEFAULT, true, true);
            assert_eq!((l.chat_width, l.detail_width), (chat, detail));
        }
    }
    #[test]
    fn panel_threshold_and_rounding() {
        assert!(!compute_three_column_layout(799.99, true, true).detail_available);
        assert_eq!(
            compute_three_column_layout(800., true, true).detail_width,
            320.
        );
        assert_eq!(
            compute_three_column_layout(1220., true, true).detail_width,
            368.
        );
        assert_eq!(
            compute_three_column_layout(1219., true, true).detail_width,
            364.
        );
        assert_eq!(
            compute_three_column_layout(810., true, false),
            ThreeColumnLayout {
                chat_width: 810.,
                detail_width: 0.,
                detail_available: true
            }
        );
        assert!(!compute_three_column_layout(1280., false, true).detail_available);
    }
    #[test]
    fn fold_and_chrome() {
        assert_eq!(
            [0., 0.5, 1.].map(|f| sidebar_width(284., f)),
            [284., 176., 68.]
        );
        assert_eq!(sidebar_label_alpha(0.), 1.);
        assert_eq!(sidebar_label_alpha(0.6), 0.);
        assert!((sidebar_label_alpha(0.5) - 0.1).abs() < 1e-10);
        assert_eq!(SIDEBAR_FOLDED / 2., FOLD_KEY_X);
        assert_eq!(
            [400., 1000., 1400.].map(search_box_width),
            [220., 320., 380.]
        );
    }
    #[test]
    fn squircle_quadrants_and_bounds() {
        let rect = Rect {
            x: -3.,
            y: 2.,
            width: 80.,
            height: 40.,
        };
        let p = squircle_points(rect, 10., 8);
        assert_eq!(p.len(), 37);
        assert_eq!(p.first(), p.last());
        assert_eq!(p[0], Point { x: 67., y: 2. });
        assert_eq!(p[8], Point { x: 77., y: 12. });
        for v in &p[..9] {
            assert!(((v.x - 67.).powi(4) + (v.y - 12.).powi(4) - 10000.).abs() < 1e-8);
        }
        assert!(
            squircle_points(rect, 80., 12)
                .iter()
                .all(|p| (-3. ..=77.).contains(&p.x) && (2. ..=42.).contains(&p.y))
        );
        assert_eq!(squircle_points(rect, 0., 4).len(), 5);
    }
}
