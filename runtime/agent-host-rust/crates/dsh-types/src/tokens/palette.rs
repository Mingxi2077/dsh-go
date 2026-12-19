use super::{Oklch, Rgb, guarded_seed, retint};
pub const BRAND_BLUE: Rgb = 0x4D6BFE;
pub const WHITE: Rgb = 0xFFFFFF;
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Preset {
    #[default]
    Mist,
    Daiqing,
    Dusk,
    Turquoise,
    Amber,
    Graphite,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Brightness {
    #[default]
    Light,
    Dark,
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Accent {
    pub seed: Rgb,
    pub pressed: Rgb,
    pub on_seed: Rgb,
    pub container: Rgb,
    pub on_container: Rgb,
    pub bubble: Rgb,
    pub glow: Rgb,
    pub haze: Rgb,
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AccentPair {
    pub light: Accent,
    pub dark: Accent,
    pub tint_hue: f64,
    pub tint_chroma: f64,
}
impl Preset {
    pub const fn accents(self) -> AccentPair {
        match self {
            Self::Mist => AccentPair {
                tint_hue: 266.0,
                tint_chroma: 1.0,
                light: Accent {
                    seed: 0x4B67B4,
                    pressed: 0x3D569D,
                    on_seed: 0xFFFFFF,
                    container: 0xDEE8FF,
                    on_container: 0x213262,
                    bubble: 0xD9E4FD,
                    glow: 0xABC3FC,
                    haze: 0xD5CBEB,
                },
                dark: Accent {
                    seed: 0x97B1F0,
                    pressed: 0x859EDC,
                    on_seed: 0x121C34,
                    container: 0x2E3C5F,
                    on_container: 0xD8E1F6,
                    bubble: 0x293144,
                    glow: 0x51679D,
                    haze: 0x514765,
                },
            },
            Self::Daiqing => AccentPair {
                tint_hue: 238.0,
                tint_chroma: 0.9,
                light: Accent {
                    seed: 0x236185,
                    pressed: 0x145071,
                    on_seed: 0xFFFFFF,
                    container: 0xDBEAF5,
                    on_container: 0x123950,
                    bubble: 0xD6E7F3,
                    glow: 0xA2CAE5,
                    haze: 0xC7D0EC,
                },
                dark: Accent {
                    seed: 0x8CB9D7,
                    pressed: 0x79A6C4,
                    on_seed: 0x0D1F2B,
                    container: 0x274152,
                    on_container: 0xD5E3ED,
                    bubble: 0x26333C,
                    glow: 0x466E88,
                    haze: 0x444C66,
                },
            },
            Self::Dusk => AccentPair {
                tint_hue: 295.0,
                tint_chroma: 0.85,
                light: Accent {
                    seed: 0x726291,
                    pressed: 0x61517D,
                    on_seed: 0xFFFFFF,
                    container: 0xEAE5F4,
                    on_container: 0x392F4C,
                    bubble: 0xE6E1F1,
                    glow: 0xC8BDE1,
                    haze: 0xE6C7D7,
                },
                dark: Accent {
                    seed: 0xB8ABD2,
                    pressed: 0xA598BF,
                    on_seed: 0x1F1A29,
                    container: 0x40394F,
                    on_container: 0xE2DEEC,
                    bubble: 0x332F3B,
                    glow: 0x6D6284,
                    haze: 0x5F4353,
                },
            },
            Self::Turquoise => AccentPair {
                tint_hue: 190.0,
                tint_chroma: 0.7,
                light: Accent {
                    seed: 0x34766F,
                    pressed: 0x296760,
                    on_seed: 0xFFFFFF,
                    container: 0xDBECE9,
                    on_container: 0x123D39,
                    bubble: 0xD6E8E6,
                    glow: 0xA3CEC8,
                    haze: 0xB9D7E3,
                },
                dark: Accent {
                    seed: 0x8DBEB7,
                    pressed: 0x7BABA4,
                    on_seed: 0x0D211F,
                    container: 0x274340,
                    on_container: 0xD6E5E2,
                    bubble: 0x263533,
                    glow: 0x47726D,
                    haze: 0x34525E,
                },
            },
            Self::Amber => AccentPair {
                tint_hue: 75.0,
                tint_chroma: 0.75,
                light: Accent {
                    seed: 0x8D6636,
                    pressed: 0x7A5528,
                    on_seed: 0xFFFFFF,
                    container: 0xF2E6D9,
                    on_container: 0x483011,
                    bubble: 0xEEE2D3,
                    glow: 0xDCBE9D,
                    haze: 0xEAC8C1,
                },
                dark: Accent {
                    seed: 0xCCAC87,
                    pressed: 0xB99975,
                    on_seed: 0x271A0C,
                    container: 0x4C3A25,
                    on_container: 0xEADFD3,
                    bubble: 0x392F24,
                    glow: 0x7F6343,
                    haze: 0x64443D,
                },
            },
            Self::Graphite => AccentPair {
                tint_hue: 262.0,
                tint_chroma: 0.25,
                light: Accent {
                    seed: 0x2C2E32,
                    pressed: 0x1D1F23,
                    on_seed: 0xFFFFFF,
                    container: 0xE3E6EC,
                    on_container: 0x2C2E32,
                    bubble: 0xE0E3E8,
                    glow: 0xBBBEC3,
                    haze: 0xCED1D6,
                },
                dark: Accent {
                    seed: 0xE5E8ED,
                    pressed: 0xCED1D6,
                    on_seed: 0x191B1E,
                    container: 0x3B3D41,
                    on_container: 0xDEE1E7,
                    bubble: 0x2E3034,
                    glow: 0x616368,
                    haze: 0x4A4D52,
                },
            },
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SemanticColors {
    pub text_tertiary: Rgb,
    pub text_disabled: Rgb,
    pub success: Rgb,
    pub on_success: Rgb,
    pub success_container: Rgb,
    pub on_success_container: Rgb,
    pub warning: Rgb,
    pub on_warning: Rgb,
    pub warning_container: Rgb,
    pub on_warning_container: Rgb,
    pub danger: Rgb,
    pub on_danger: Rgb,
    pub danger_container: Rgb,
    pub on_danger_container: Rgb,
    pub info: Rgb,
    pub info_container: Rgb,
    pub on_info_container: Rgb,
    pub diff_add_bg: Rgb,
    pub diff_add_fg: Rgb,
    pub diff_del_bg: Rgb,
    pub diff_del_fg: Rgb,
    pub diff_hunk_fg: Rgb,
    pub code_well_bg: Rgb,
    pub code_well_header: Rgb,
    pub code_well_fg: Rgb,
    pub code_well_border: Rgb,
    pub line_number_fg: Rgb,
    pub ansi: [Rgb; 16],
    pub identity: [Rgb; 8],
    pub on_identity: [Rgb; 8],
    pub tool_containers: [Rgb; 8],
    pub on_tool_containers: [Rgb; 8],
}
const LIGHT: SemanticColors = SemanticColors {
    text_tertiary: 0x646974,
    text_disabled: 0xA1A5AC,
    success: 0x337250,
    on_success: 0xF7FBF9,
    success_container: 0xD9F0E1,
    on_success_container: 0x153F29,
    warning: 0x936123,
    on_warning: 0xFCFAF6,
    warning_container: 0xF9E9CE,
    on_warning_container: 0x55350D,
    danger: 0xA54743,
    on_danger: 0xFDF9F8,
    danger_container: 0xFFE2E0,
    on_danger_container: 0x642724,
    info: 0x2971A7,
    info_container: 0xDBECFC,
    on_info_container: 0x123B5A,
    diff_add_bg: 0xDCF4E3,
    diff_add_fg: 0x1F613C,
    diff_del_bg: 0xFFE4E2,
    diff_del_fg: 0x923A37,
    diff_hunk_fg: 0x4F5562,
    code_well_bg: 0xEDF0F6,
    code_well_header: 0xE7EBF3,
    code_well_fg: 0x1E232E,
    code_well_border: 0xDBDEE5,
    line_number_fg: 0x7D8088,
    ansi: [
        0x1E232E, 0x903C39, 0x1B6C36, 0x775300, 0x2E5A9A, 0x774382, 0x006770, 0x494D55, 0x666970,
        0xA14B46, 0x2D7B44, 0x876114, 0x3C69AA, 0x865192, 0x007781, 0x2A2E36,
    ],
    identity: [
        0xDAECFF, 0xE9E6FF, 0xF9E1F3, 0xFFE2E0, 0xF8E6D1, 0xE0EFD8, 0xD3F1E9, 0xD1F0F8,
    ],
    on_identity: [
        0x173F65, 0x3E3463, 0x562B4E, 0x602A2A, 0x563500, 0x2A4618, 0x00483D, 0x004552,
    ],
    tool_containers: [
        0xE6EAF2, 0xDAECFF, 0xFAE6CD, 0xEDE5FE, 0xD7F1E2, 0xF9E2F0, 0xD0F1F0, 0xE7E9EF,
    ],
    on_tool_containers: [
        0x343D51, 0x173F65, 0x543600, 0x443261, 0x034A2E, 0x582B4A, 0x004747, 0x363D4C,
    ],
};
const DARK: SemanticColors = SemanticColors {
    text_tertiary: 0x9A9EA9,
    text_disabled: 0x656971,
    success: 0x8BCCA6,
    on_success: 0x0C2518,
    success_container: 0x233F2F,
    on_success_container: 0xC9E7D4,
    warning: 0xE6BD7C,
    on_warning: 0x2F1E06,
    warning_container: 0x4C371D,
    on_warning_container: 0xF4E2C3,
    danger: 0xE69089,
    on_danger: 0x331513,
    danger_container: 0x542C29,
    on_danger_container: 0xF8D9D7,
    info: 0x8CBDE8,
    info_container: 0x253C4F,
    on_info_container: 0xD1E4F4,
    diff_add_bg: 0x1C3424,
    diff_add_fg: 0x98D5AC,
    diff_del_bg: 0x422423,
    diff_del_fg: 0xF2A7A1,
    diff_hunk_fg: 0xB6BBC5,
    code_well_bg: 0x14171E,
    code_well_header: 0x1A1E26,
    code_well_fg: 0xE6E9F0,
    code_well_border: 0x2F333A,
    line_number_fg: 0x71747D,
    ansi: [
        0x7C8089, 0xDE958E, 0x81BB8D, 0xC9A567, 0x87ADE4, 0xC499CE, 0x5DBBC6, 0xCED1D8, 0x9A9EA7,
        0xF9AEA7, 0x9AD5A5, 0xE3BE80, 0xA0C6FF, 0xDEB2E9, 0x78D5E0, 0xF0F2F6,
    ],
    identity: [
        0x243A50, 0x38334F, 0x472E42, 0x4E2E2D, 0x47341A, 0x2D3E24, 0x174038, 0x153E47,
    ],
    on_identity: [
        0xC5DEF8, 0xDBD6F7, 0xEFD0E7, 0xF7D0CD, 0xEED7BB, 0xCEE2C4, 0xBCE5DB, 0xBAE3ED,
    ],
    tool_containers: [
        0x303540, 0x21374E, 0x443116, 0x39304B, 0x1D3D2D, 0x452C3D, 0x0F3D3D, 0x32353D,
    ],
    on_tool_containers: [
        0xD1D8E5, 0xC0DBF8, 0xEBD3B4, 0xDCD1F3, 0xBDE2CD, 0xEDCCE1, 0xB3E2E1, 0xD3D7E1,
    ],
};
impl AccentPair {
    pub fn derive(pick: Rgb) -> Self {
        let o = Oklch::from_rgb(pick);
        let c = o.c.min(0.13);
        let h = o.h;
        let k = (c / 0.1255).min(1.);
        let tint_chroma = 0.8 * k;
        let tint = |rgb| retint(rgb, h - 266., tint_chroma);
        let tone = |l, ratio| Oklch { l, c: c * ratio, h }.to_rgb();
        let on_dark = tone(0.231, 0.39);
        let l = o.l.clamp(0.30, 0.60);
        let seed = guarded_seed(Oklch { l, c, h }, false, tint(0xDFE4EE), WHITE);
        let dark = guarded_seed(
            Oklch {
                l: (l + 0.234).min(0.93),
                c: c * 0.76,
                h,
            },
            true,
            tint(0x343944),
            on_dark,
        );
        Self {
            tint_hue: h,
            tint_chroma,
            light: Accent {
                seed,
                pressed: tone(Oklch::from_rgb(seed).l - 0.06, 0.95),
                on_seed: WHITE,
                container: tone(0.93, 0.26),
                on_container: tone(0.33, 0.70),
                bubble: tone(0.918, 0.29),
                glow: tone(0.819, 0.68),
                haze: Oklch {
                    l: 0.86,
                    c: 0.045 * k,
                    h: h + 33.,
                }
                .to_rgb(),
            },
            dark: Accent {
                seed: dark,
                pressed: tone(Oklch::from_rgb(dark).l - 0.06, 0.76),
                on_seed: on_dark,
                container: tone(0.361, 0.51),
                on_container: tone(0.909, 0.24),
                bubble: tone(0.314, 0.29),
                glow: tone(0.52, 0.72),
                haze: Oklch {
                    l: 0.42,
                    c: 0.05 * k,
                    h: h + 33.,
                }
                .to_rgb(),
            },
        }
    }
}

pub fn identity_index(key: &str) -> usize {
    let hash = key.encode_utf16().fold(0x811c9dc5u32, |hash, u| {
        (hash ^ u32::from(u)).wrapping_mul(0x01000193)
    });
    (hash % 8) as usize
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Paint {
    pub rgb: Rgb,
    pub alpha: f64,
}
impl Paint {
    pub const fn new(rgb: Rgb, alpha: f64) -> Self {
        Self { rgb, alpha }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ThemePalette {
    pub brightness: Brightness,
    pub accent: Accent,
    pub inverse_primary: Rgb,
    pub backdrop_top: Rgb,
    pub backdrop_bottom: Rgb,
    pub surface: Rgb,
    pub lowest: Rgb,
    pub low: Rgb,
    pub container: Rgb,
    pub high: Rgb,
    pub highest: Rgb,
    pub text: Rgb,
    pub muted: Rgb,
    pub outline: Rgb,
    pub rule: Rgb,
    pub shadow: Rgb,
    pub scrim: Paint,
    pub secondary: Rgb,
    pub on_secondary: Rgb,
    pub secondary_container: Paint,
    pub on_secondary_container: Rgb,
    pub tertiary: Rgb,
    pub on_tertiary: Rgb,
    pub tertiary_container: Rgb,
    pub on_tertiary_container: Rgb,
    pub inverse_surface: Rgb,
    pub on_inverse_surface: Rgb,
    pub smoke: Rgb,
    pub sheet: Rgb,
    pub comment: Rgb,
    pub terminal: Rgb,
    pub terminal_key: Rgb,
    pub semantic: SemanticColors,
    pub honey: Rgb,
}
impl Default for ThemePalette {
    fn default() -> Self {
        Self::new(Preset::Mist, Brightness::Light)
    }
}
impl ThemePalette {
    pub fn new(preset: Preset, brightness: Brightness) -> Self {
        Self::from_accents(preset.accents(), brightness)
    }
    pub fn from_accents(pair: AccentPair, brightness: Brightness) -> Self {
        let t = |rgb| retint(rgb, pair.tint_hue - 266., pair.tint_chroma);
        let dark = brightness == Brightness::Dark;
        let n = |light, d| t(if dark { d } else { light });
        let mut semantic = if dark { DARK } else { LIGHT };
        semantic.text_tertiary = t(semantic.text_tertiary);
        semantic.text_disabled = t(semantic.text_disabled);
        semantic.diff_hunk_fg = t(semantic.diff_hunk_fg);
        semantic.code_well_bg = t(semantic.code_well_bg);
        semantic.code_well_header = t(semantic.code_well_header);
        semantic.code_well_fg = t(semantic.code_well_fg);
        semantic.code_well_border = t(semantic.code_well_border);
        semantic.line_number_fg = t(semantic.line_number_fg);
        let text = n(0x1E232E, 0xE6E9F0);
        Self {
            brightness,
            accent: if dark { pair.dark } else { pair.light },
            inverse_primary: if dark {
                pair.light.seed
            } else {
                pair.dark.seed
            },
            backdrop_top: n(0xEBF1FE, 0x1D222C),
            backdrop_bottom: n(0xF6F7FC, 0x1B1C23),
            surface: n(0xF0F4FD, 0x1C1F28),
            lowest: n(0xFBFCFF, 0x14171E),
            low: n(0xF6F9FE, 0x232730),
            container: n(0xEEF1F9, 0x272C36),
            high: n(0xE7EBF4, 0x2D323C),
            highest: n(0xDFE4EE, 0x343944),
            text,
            muted: n(0x4F5562, 0xB6BBC5),
            outline: n(0x7E838D, 0x737781),
            rule: n(0xDCE0E8, 0x343841),
            shadow: n(0x0B152D, 0x03060D),
            scrim: if dark {
                Paint::new(0, 0.48)
            } else {
                Paint::new(t(0x0B111F), 0.32)
            },
            secondary: n(0x545E6F, 0xB3BED2),
            on_secondary: if dark { t(0x1A2230) } else { WHITE },
            secondary_container: if dark {
                Paint::new(WHITE, 23. / 255.)
            } else {
                Paint::new(t(0xE2E6F0), 1.)
            },
            on_secondary_container: text,
            tertiary: if dark { 0xBEAEDE } else { 0x6B578F },
            on_tertiary: if dark { 0x251C36 } else { WHITE },
            tertiary_container: if dark { 0x3E3451 } else { 0xECE5FB },
            on_tertiary_container: if dark { 0xE4DDF3 } else { 0x3B2C54 },
            inverse_surface: n(0x252A35, 0xE6E9F0),
            on_inverse_surface: n(0xECEEF4, 0x1E232E),
            smoke: t(0x292E39),
            sheet: n(0xF6F9FE, 0x232832),
            comment: n(0x636975, 0x868C97),
            terminal: t(0x12151C),
            terminal_key: t(0x262A33),
            semantic,
            honey: if dark { 0xF0B548 } else { 0xD9931A },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokens::contrast_ratio;
    #[test]
    fn mist_light_and_dark() {
        let l = ThemePalette::default();
        let d = ThemePalette::new(Preset::Mist, Brightness::Dark);
        assert_eq!(
            [l.lowest, l.low, l.container, l.high, l.highest],
            [0xFBFCFF, 0xF6F9FE, 0xEEF1F9, 0xE7EBF4, 0xDFE4EE]
        );
        assert_eq!(
            [d.lowest, d.low, d.container, d.high, d.highest],
            [0x14171E, 0x232730, 0x272C36, 0x2D323C, 0x343944]
        );
        assert_eq!(
            [l.accent.bubble, d.accent.bubble, l.honey, d.honey],
            [0xD9E4FD, 0x293144, 0xD9931A, 0xF0B548]
        );
        assert_eq!(
            [
                l.semantic.success,
                l.semantic.warning,
                l.semantic.danger,
                l.semantic.info
            ],
            [0x337250, 0x936123, 0xA54743, 0x2971A7]
        );
        assert_eq!(
            [
                d.semantic.success,
                d.semantic.warning,
                d.semantic.danger,
                d.semantic.info
            ],
            [0x8BCCA6, 0xE6BD7C, 0xE69089, 0x8CBDE8]
        );
    }
    #[test]
    fn six_presets_retint_neutrals_not_status() {
        use Preset::*;
        for (p, s, d) in [
            (Mist, 0x4B67B4, 0x97B1F0),
            (Daiqing, 0x236185, 0x8CB9D7),
            (Dusk, 0x726291, 0xB8ABD2),
            (Turquoise, 0x34766F, 0x8DBEB7),
            (Amber, 0x8D6636, 0xCCAC87),
            (Graphite, 0x2C2E32, 0xE5E8ED),
        ] {
            let l = ThemePalette::new(p, Brightness::Light);
            let dark = ThemePalette::new(p, Brightness::Dark);
            assert_eq!((l.accent.seed, dark.accent.seed), (s, d));
            assert_eq!(l.semantic.success, LIGHT.success);
            assert_eq!(l.semantic.code_well_fg, l.text);
            assert_eq!(dark.semantic.diff_hunk_fg, dark.muted);
            if p != Mist {
                assert_ne!(l.surface, ThemePalette::default().surface);
            }
        }
    }
    #[test]
    fn custom_seeds_guard_both_contrasts() {
        for pick in [0, 0xffffff, 0xffff00, 0x123456, 0x22bbff, 0xff00ff] {
            for b in [Brightness::Dark, Brightness::Light] {
                let t = ThemePalette::from_accents(AccentPair::derive(pick), b);
                assert!(contrast_ratio(t.accent.seed, t.highest) >= 3.);
                assert!(contrast_ratio(t.accent.seed, t.accent.on_seed) >= 4.5);
            }
        }
    }
    #[test]
    fn identity_hash_is_stable() {
        assert_eq!(identity_index(""), 5);
        assert_eq!(identity_index("😀"), 0);
    }
}
