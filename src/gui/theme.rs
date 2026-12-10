//! Colors, fonts and sizes of the window.

use eframe::egui::{self, Color32, FontData, FontDefinitions, FontFamily, FontId, Stroke};
use std::sync::Arc;

const fn rgb(hex: u32) -> Color32 {
    Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

pub const BG: Color32 = rgb(0x141418);
pub const SURFACE: Color32 = rgb(0x1E1E24);
pub const SURFACE_DIM: Color32 = rgb(0x1A1A1F);
pub const INPUT_BG: Color32 = rgb(0x121216);
pub const BORDER: Color32 = rgb(0x2C2C36);
/// Text field border and dashed placeholder borders.
pub const BORDER_STRONG: Color32 = rgb(0x34343F);
/// Border of secondary buttons.
pub const BORDER_BUTTON: Color32 = rgb(0x3A3A46);
pub const BUTTON_SECONDARY: Color32 = rgb(0x2A2A33);
pub const TEXT: Color32 = rgb(0xECECF1);
pub const TEXT_MUTED: Color32 = rgb(0x9A9AA8);
pub const TEXT_FAINT: Color32 = rgb(0x8A8A98);
pub const PLACEHOLDER: Color32 = rgb(0x6E6E7C);
pub const ACCENT: Color32 = rgb(0x6D5CE8);
pub const ACCENT_SOFT: Color32 = rgb(0x2A2640);
pub const ACCENT_TEXT: Color32 = rgb(0xB3A8FF);
pub const OK: Color32 = rgb(0x3DD68C);
pub const OK_TEXT: Color32 = rgb(0x5EE0A6);
pub const OK_BG: Color32 = rgb(0x16302A);
pub const WARN: Color32 = rgb(0xE0A93B);
pub const WARN_TEXT: Color32 = rgb(0xE8B85A);
pub const WARN_BG: Color32 = rgb(0x2E2614);
pub const DANGER: Color32 = rgb(0xF0687E);
pub const DANGER_TEXT: Color32 = rgb(0xFF8A9A);
pub const DANGER_BORDER: Color32 = rgb(0x5A2A33);
pub const DANGER_BG: Color32 = rgb(0x301A1F);
/// Avatar and name of a peer that is still connecting.
pub const IDLE_AVATAR: Color32 = rgb(0x24242B);
pub const IDLE_NAME: Color32 = rgb(0xC4C4CF);

pub const WIDTH: f32 = 460.0;
pub const PAD_X: f32 = 28.0;
/// Space between blocks.
pub const GAP: f32 = 14.0;

pub const R_CARD: u8 = 14;
pub const R_CONTROL: u8 = 10;

pub fn border() -> Stroke {
    Stroke::new(1.0, BORDER)
}

const INTER_MEDIUM: &str = "inter-medium";
const INTER_SEMIBOLD: &str = "inter-semibold";
const INTER_BOLD: &str = "inter-bold";
const MONO_BOLD: &str = "mono-bold";
const ICONS: &str = "icons";

/// Phosphor icons.
pub fn icons(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(ICONS.into()))
}

pub fn inter(size: f32) -> FontId {
    FontId::proportional(size)
}

pub fn inter_medium(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(INTER_MEDIUM.into()))
}

pub fn inter_semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(INTER_SEMIBOLD.into()))
}

pub fn inter_bold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(INTER_BOLD.into()))
}

/// JetBrains Mono Medium.
pub fn mono(size: f32) -> FontId {
    FontId::monospace(size)
}

pub fn mono_bold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(MONO_BOLD.into()))
}

/// Installs the fonts and the dark style.
pub fn install(ctx: &egui::Context) {
    ctx.set_fonts(fonts());
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.all_styles_mut(|style| {
        use egui::TextStyle;
        style.text_styles = [
            (TextStyle::Heading, inter_bold(19.0)),
            (TextStyle::Body, inter(13.0)),
            (TextStyle::Button, inter_semibold(13.0)),
            (TextStyle::Small, inter(12.0)),
            (TextStyle::Monospace, mono(13.0)),
        ]
        .into();
        style.spacing.item_spacing = egui::vec2(8.0, 0.0);
        style.interaction.selectable_labels = false;
        let v = &mut style.visuals;
        v.panel_fill = BG;
        v.window_fill = SURFACE;
        v.window_stroke = border();
        v.extreme_bg_color = INPUT_BG;
        v.selection.bg_fill = ACCENT;
        v.selection.stroke = Stroke::new(1.0, TEXT);
        v.text_cursor.stroke = Stroke::new(1.5, TEXT);
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
        v.widgets.noninteractive.bg_stroke = border();
        v.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT);
        v.widgets.hovered.fg_stroke = Stroke::new(1.0, TEXT);
        v.widgets.active.fg_stroke = Stroke::new(1.0, TEXT);
    });
}

fn fonts() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    let mut add = |name: &str, bytes: &'static [u8]| {
        fonts
            .font_data
            .insert(name.into(), Arc::new(FontData::from_static(bytes)));
    };
    add(
        "inter",
        include_bytes!("../../assets/fonts/Inter-Regular.ttf"),
    );
    add(
        INTER_MEDIUM,
        include_bytes!("../../assets/fonts/Inter-Medium.ttf"),
    );
    add(
        INTER_SEMIBOLD,
        include_bytes!("../../assets/fonts/Inter-SemiBold.ttf"),
    );
    add(
        INTER_BOLD,
        include_bytes!("../../assets/fonts/Inter-Bold.ttf"),
    );
    add(
        "mono",
        include_bytes!("../../assets/fonts/JetBrainsMono-Medium.ttf"),
    );
    add(
        MONO_BOLD,
        include_bytes!("../../assets/fonts/JetBrainsMono-Bold.ttf"),
    );
    add(ICONS, egui_phosphor::Variant::Regular.font_bytes());

    let families = &mut fonts.families;
    // Inter has glyphs of its own in the private use area, so icons get their own family.
    families.insert(FontFamily::Name(ICONS.into()), vec![ICONS.into()]);
    let proportional = families.entry(FontFamily::Proportional).or_default();
    proportional.insert(0, "inter".into());
    let fallback = proportional.clone();
    families
        .entry(FontFamily::Monospace)
        .or_default()
        .insert(0, "mono".into());
    for name in [INTER_MEDIUM, INTER_SEMIBOLD, INTER_BOLD, MONO_BOLD] {
        let mut list = vec![name.to_string()];
        list.extend(fallback.iter().cloned());
        families.insert(FontFamily::Name(name.into()), list);
    }
    fonts
}
