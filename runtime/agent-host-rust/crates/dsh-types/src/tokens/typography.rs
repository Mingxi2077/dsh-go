pub const MONO_FAMILY: &str = "JetBrainsMono";
pub const MONO_DISABLED_FEATURES: [&str; 2] = ["calt", "liga"];
pub const MONO_FALLBACK: [&str; 5] = [
    "monospace",
    "Noto Sans Mono CJK SC",
    "Noto Sans CJK SC",
    "Noto Sans SC",
    "Microsoft YaHei UI",
];
pub const WINDOWS_FAMILIES: [&str; 4] = [
    "Noto Sans SC",
    "Microsoft YaHei UI",
    "Segoe UI",
    "Segoe UI Emoji",
];
pub const MATH_SCALE: f64 = 1.2;
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextStyle {
    pub size: f64,
    pub weight: u16,
    pub height: f64,
    pub letter_spacing: f64,
}
const fn style(size: f64, weight: u16, height: f64, letter_spacing: f64) -> TextStyle {
    TextStyle {
        size,
        weight,
        height,
        letter_spacing,
    }
}
pub const MONO: TextStyle = style(13., 400, 1.55, 0.);
pub const MONO_SMALL: TextStyle = style(12., 400, 1.5, 0.);
pub const MONO_LABEL: TextStyle = style(12., 400, 1.35, 0.);
pub const WORDMARK: TextStyle = style(18., 600, 1.2, 0.6);
pub const EYEBROW: TextStyle = style(12., 600, 1.35, 0.8);
pub const DISPLAY_LARGE: TextStyle = style(36., 300, 1.2, 0.);
pub const DISPLAY_MEDIUM: TextStyle = style(32., 300, 1.2, 0.);
pub const DISPLAY_SMALL: TextStyle = style(28., 300, 1.25, 0.);
pub const HEADLINE_LARGE: TextStyle = style(26., 600, 1.3, 0.);
pub const HEADLINE_MEDIUM: TextStyle = style(22., 600, 1.3, 0.);
pub const HEADLINE_SMALL: TextStyle = style(20., 600, 1.35, 0.);
pub const TITLE_LARGE: TextStyle = style(18., 600, 1.4, 0.);
pub const TITLE_MEDIUM: TextStyle = style(16., 600, 1.45, 0.);
pub const TITLE_SMALL: TextStyle = style(14., 600, 1.45, 0.);
pub const BODY_LARGE: TextStyle = style(16., 400, 1.65, 0.);
pub const BODY_MEDIUM: TextStyle = style(14., 400, 1.55, 0.);
pub const BODY_SMALL: TextStyle = style(12., 400, 1.5, 0.);
pub const LABEL_LARGE: TextStyle = style(14., 600, 1.4, 0.1);
pub const LABEL_MEDIUM: TextStyle = style(12., 600, 1.35, 0.2);
pub const LABEL_SMALL: TextStyle = style(11., 400, 1.35, 0.2);
