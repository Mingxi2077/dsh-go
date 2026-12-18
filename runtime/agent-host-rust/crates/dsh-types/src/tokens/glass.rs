use super::{Brightness, Paint, Point, ThemePalette, WHITE};
pub const DESKTOP_MAX_BLUR_SIGMA: f64 = 10.;
pub const HAIRLINE_WIDTH: f64 = 0.5;
pub const RIM_FADE_END: f64 = 0.45;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlassTier {
    Chrome,
    Sheet,
    Card,
    Pill,
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shadow {
    pub paint: Paint,
    pub blur_radius: f64,
    pub offset_y: f64,
}
#[derive(Debug, Clone, PartialEq)]
pub struct GlassStyle {
    pub fill: Paint,
    pub fallback_fill: Paint,
    pub hairline: Paint,
    pub hairline_width: f64,
    pub rim: Paint,
    pub blur_sigma: f64,
    pub saturation: f64,
    pub shadows: Vec<Shadow>,
}
impl GlassStyle {
    pub fn desktop_blur_sigma(&self) -> f64 {
        self.blur_sigma.min(DESKTOP_MAX_BLUR_SIGMA)
    }
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Glow {
    pub center: Point,
    pub radius: f64,
    pub color: Paint,
}
impl ThemePalette {
    pub fn glows(&self, w: f64, h: f64) -> [Glow; 2] {
        let dark = self.brightness == Brightness::Dark;
        let longest = w.max(h);
        [
            Glow {
                center: Point { x: 0.92 * w, y: 0. },
                radius: 0.62 * longest,
                color: Paint::new(self.accent.glow, if dark { 0.28 } else { 0.42 }),
            },
            Glow {
                center: Point { x: 0., y: h },
                radius: 0.55 * longest,
                color: Paint::new(self.accent.haze, if dark { 0.24 } else { 0.38 }),
            },
        ]
    }
    pub fn glass(&self, tier: GlassTier) -> GlassStyle {
        use GlassTier::*;
        let dark = self.brightness == Brightness::Dark;
        let white = |a| Paint::new(WHITE, a);
        let shadow = |alpha, blur_radius, offset_y| Shadow {
            paint: Paint::new(if dark { 0 } else { self.shadow }, alpha),
            blur_radius,
            offset_y,
        };
        let (fill, fallback_fill, line, rim) = match (dark, tier) {
            (false, Chrome) => (white(0.70), Paint::new(self.lowest, 0.96), 0.08, 0.85),
            (false, Sheet) => (
                Paint::new(self.sheet, 0.82),
                Paint::new(self.sheet, 1.),
                0.07,
                0.90,
            ),
            (false, Card) => (white(0.62), white(0.72), 0.06, 0.70),
            (false, Pill) => (white(0.55), white(0.66), 0.07, 0.75),
            (true, Chrome) => (
                Paint::new(self.smoke, 0.72),
                Paint::new(self.smoke, 0.97),
                0.09,
                0.12,
            ),
            (true, Sheet) => (
                Paint::new(self.sheet, 0.86),
                Paint::new(self.sheet, 1.),
                0.08,
                0.10,
            ),
            (true, Card) => (white(0.05), white(0.06), 0.07, 0.06),
            (true, Pill) => (white(0.06), white(0.07), 0.08, 0.08),
        };
        let (blur_sigma, saturation, shadows) = match tier {
            Chrome => (
                18.,
                if dark { 1.2 } else { 1.3 },
                vec![
                    shadow(if dark { 0.35 } else { 0.08 }, 24., 8.),
                    shadow(if dark { 0.25 } else { 0.05 }, 3., 1.),
                ],
            ),
            Sheet => (
                24.,
                if dark { 1.2 } else { 1.4 },
                vec![shadow(if dark { 0.40 } else { 0.10 }, 32., 8.)],
            ),
            Card | Pill => (0., 1., vec![]),
        };
        GlassStyle {
            fill,
            fallback_fill,
            hairline_width: HAIRLINE_WIDTH,
            hairline: Paint::new(if dark { WHITE } else { self.shadow }, line),
            rim: white(rim),
            blur_sigma,
            saturation,
            shadows,
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokens::Preset;
    #[test]
    fn longest_side_and_corner_glows() {
        for (b, primary, secondary) in [
            (
                Brightness::Light,
                Paint::new(0xABC3FC, 0.42),
                Paint::new(0xD5CBEB, 0.38),
            ),
            (
                Brightness::Dark,
                Paint::new(0x51679D, 0.28),
                Paint::new(0x514765, 0.24),
            ),
        ] {
            for (w, h) in [(1000., 700.), (700., 1000.)] {
                let [g, haze] = ThemePalette::new(Preset::Mist, b).glows(w, h);
                assert_eq!(
                    g,
                    Glow {
                        center: Point { x: w * 0.92, y: 0. },
                        radius: 620.,
                        color: primary
                    }
                );
                assert_eq!(
                    haze,
                    Glow {
                        center: Point { x: 0., y: h },
                        radius: 550.,
                        color: secondary
                    }
                );
            }
        }
    }
    #[test]
    fn tiers_separate_design_sigma_from_desktop_cap() {
        use GlassTier::*;
        for b in [Brightness::Light, Brightness::Dark] {
            let t = ThemePalette::new(Preset::Mist, b);
            let [c, s, a, p] = [Chrome, Sheet, Card, Pill].map(|tier| t.glass(tier));
            assert_eq!((c.blur_sigma, s.blur_sigma), (18., 24.));
            assert_eq!(
                [&c, &s, &a, &p].map(GlassStyle::desktop_blur_sigma),
                [10., 10., 0., 0.]
            );
            assert_eq!([&c, &s, &a, &p].map(|x| x.shadows.len()), [2, 1, 0, 0]);
            assert_eq!(c.shadows[1].offset_y, 1.);
            assert_eq!(
                [&c, &s, &a, &p].map(|x| x.fill.alpha),
                if b == Brightness::Light {
                    [0.70, 0.82, 0.62, 0.55]
                } else {
                    [0.72, 0.86, 0.05, 0.06]
                }
            );
        }
    }
}
