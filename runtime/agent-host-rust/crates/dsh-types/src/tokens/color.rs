//! Opaque colors are 0xRRGGBB, directly usable by gpui::rgb.
pub type Rgb = u32;
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Oklch {
    pub l: f64,
    pub c: f64,
    pub h: f64,
}

fn linear(color: Rgb) -> [f64; 3] {
    [16, 8, 0].map(|shift| {
        let v = ((color >> shift) & 255u32) as f64 / 255.;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    })
}
impl Oklch {
    pub fn from_rgb(rgb: Rgb) -> Self {
        let [r, g, b] = linear(rgb);
        let lp = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).cbrt();
        let mp = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).cbrt();
        let sp = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).cbrt();
        let l = 0.2104542553 * lp + 0.7936177850 * mp - 0.0040720468 * sp;
        let a = 1.9779984951 * lp - 2.4285922050 * mp + 0.4505937099 * sp;
        let b = 0.0259040371 * lp + 0.7827717662 * mp - 0.8086757660 * sp;
        Self {
            l,
            c: a.hypot(b),
            h: b.atan2(a).to_degrees().rem_euclid(360.),
        }
    }
    pub fn to_rgb(self) -> Rgb {
        let (sin, cos) = self.h.to_radians().sin_cos();
        let calc = |c: f64| {
            let (a, b) = (c * cos, c * sin);
            let l = (self.l + 0.3963377774 * a + 0.2158037573 * b).powi(3);
            let m = (self.l - 0.1055613458 * a - 0.0638541728 * b).powi(3);
            let s = (self.l - 0.0894841775 * a - 1.2914855480 * b).powi(3);
            [
                4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
                -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
                -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s,
            ]
        };
        let in_gamut = |v: [f64; 3]| v.iter().all(|x| (-0.0001..=1.0001).contains(x));
        let mut rgb = calc(self.c);
        if !in_gamut(rgb) {
            let (mut lo, mut hi) = (0., self.c);
            for _ in 0..24 {
                let mid = (lo + hi) / 2.;
                if in_gamut(calc(mid)) {
                    lo = mid
                } else {
                    hi = mid
                }
            }
            rgb = calc(lo);
        }
        rgb.into_iter().fold(0, |color, v| {
            let v = v.clamp(0., 1.);
            let gamma = if v <= 0.0031308 {
                12.92 * v
            } else {
                1.055 * v.powf(1. / 2.4) - 0.055
            };
            (color << 8) | (gamma * 255.).round() as u32
        })
    }
}
pub fn retint(rgb: Rgb, hue_shift: f64, chroma_scale: f64) -> Rgb {
    if hue_shift == 0. && chroma_scale == 1. {
        return rgb;
    }
    let o = Oklch::from_rgb(rgb);
    Oklch {
        l: o.l,
        c: o.c * chroma_scale,
        h: (o.h + hue_shift).rem_euclid(360.),
    }
    .to_rgb()
}
pub fn contrast_ratio(a: Rgb, b: Rgb) -> f64 {
    let lum = |rgb| {
        let [r, g, b] = linear(rgb);
        0.2126 * r + 0.7152 * g + 0.0722 * b
    };
    let (a, b) = (lum(a), lum(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}
pub fn guarded_seed(start: Oklch, dark: bool, surface: Rgb, on_accent: Rgb) -> Rgb {
    let ok = |c| contrast_ratio(c, surface) >= 3. && contrast_ratio(on_accent, c) >= 4.5;
    let first = start.to_rgb();
    if ok(first) {
        return first;
    }
    let (mut pass, mut fail) = (if dark { 1. } else { 0. }, start.l);
    for _ in 0..24 {
        let mid = (pass + fail) / 2.;
        if ok(Oklch { l: mid, ..start }.to_rgb()) {
            pass = mid
        } else {
            fail = mid
        }
    }
    Oklch { l: pass, ..start }.to_rgb()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn srgb_round_trip() {
        for color in [
            0, 0xffffff, 0xff0000, 0x00ff00, 0x0000ff, 0x4b67b4, 0x14171e, 0x0b152d,
        ] {
            assert_eq!(Oklch::from_rgb(color).to_rgb(), color);
        }
        let red = Oklch::from_rgb(0xff0000);
        assert!((red.l - 0.627955).abs() < 1e-6);
        assert!((red.h - 29.234).abs() < 0.001);
    }
    #[test]
    fn gamut_mapping_preserves_lightness_and_hue() {
        let rgb = Oklch {
            l: 0.62,
            c: 0.9,
            h: 230.,
        }
        .to_rgb();
        let o = Oklch::from_rgb(rgb);
        assert!((o.l - 0.62).abs() < 0.003);
        assert!((o.h - 230.).abs() < 1.);
        assert!(o.c < 0.2);
        assert_eq!(retint(rgb, 0., 1.), rgb);
        assert_eq!(contrast_ratio(0, 0xffffff), 21.);
    }
}
