use alacritty_terminal::{
    term::color::Colors,
    vte::ansi::{Color, NamedColor, Rgb},
};
use fief_core::theme::{MIN_TEXT_CONTRAST, Theme, contrast_ratio};

pub fn to_rgb(value: u32) -> Rgb {
    Rgb {
        r: (value >> 16) as u8,
        g: (value >> 8) as u8,
        b: value as u8,
    }
}

fn from_rgb(rgb: Rgb) -> u32 {
    (u32::from(rgb.r) << 16) | (u32::from(rgb.g) << 8) | u32::from(rgb.b)
}

pub(crate) fn ensure_text_contrast(foreground: u32, background: u32) -> u32 {
    if contrast_ratio(foreground, background) >= MIN_TEXT_CONTRAST {
        return foreground;
    }

    let original = to_rgb(foreground);
    let (preferred, opposite) = if original.luminance() > to_rgb(background).luminance() {
        (0xffffff, 0x000000)
    } else {
        (0x000000, 0xffffff)
    };
    let preferred_contrast = contrast_ratio(preferred, background);
    let target = if preferred_contrast >= MIN_TEXT_CONTRAST {
        preferred
    } else if contrast_ratio(opposite, background) > preferred_contrast {
        opposite
    } else {
        return preferred;
    };

    const STEPS: u16 = 20;
    let limit = to_rgb(target);
    for step in 1..STEPS {
        let blend = |channel: u8, limit: u8| {
            let value = u16::from(channel) * (STEPS - step) + u16::from(limit) * step;
            ((value + STEPS / 2) / STEPS) as u8
        };
        let adjusted = from_rgb(Rgb {
            r: blend(original.r, limit.r),
            g: blend(original.g, limit.g),
            b: blend(original.b, limit.b),
        });
        if contrast_ratio(adjusted, background) >= MIN_TEXT_CONTRAST {
            return adjusted;
        }
    }
    target
}

pub(crate) fn is_theme_text_color(color: Color, colors: &Colors) -> bool {
    let index = match color {
        Color::Indexed(index @ 0..=15) => usize::from(index),
        Color::Named(name) if (name as usize) < 16 => name as usize,
        Color::Named(name @ (NamedColor::Foreground | NamedColor::Background)) => name as usize,
        Color::Named(NamedColor::BrightForeground) => {
            return colors[NamedColor::BrightForeground].is_none()
                && colors[NamedColor::Foreground].is_none();
        }
        _ => return false,
    };
    colors[index].is_none()
}

pub(crate) fn dim_color(foreground: u32, background: u32) -> u32 {
    let channel = |shift: u32| {
        let foreground = (foreground >> shift) & 0xff;
        let background = (background >> shift) & 0xff;
        ((2 * foreground + background) / 3) << shift
    };
    channel(16) | channel(8) | channel(0)
}

pub(crate) trait TerminalPalette {
    fn color_at(&self, colors: &Colors, index: usize) -> u32;
    fn resolve(&self, color: Color, colors: &Colors) -> u32;
}

impl TerminalPalette for Theme {
    fn color_at(&self, colors: &Colors, index: usize) -> u32 {
        const FOREGROUND: usize = NamedColor::Foreground as usize;
        const BACKGROUND: usize = NamedColor::Background as usize;
        const CURSOR: usize = NamedColor::Cursor as usize;
        const DIM_BLACK: usize = NamedColor::DimBlack as usize;
        const DIM_WHITE: usize = NamedColor::DimWhite as usize;
        const BRIGHT_FOREGROUND: usize = NamedColor::BrightForeground as usize;
        const DIM_FOREGROUND: usize = NamedColor::DimForeground as usize;

        if let Some(color) = colors[index] {
            return from_rgb(color);
        }
        match index {
            0..=255 => self.indexed(index as u8),
            FOREGROUND => self.terminal_foreground,
            BACKGROUND => self.terminal_background,
            CURSOR => self.cursor,
            DIM_BLACK..=DIM_WHITE => dim_color(
                self.color_at(colors, index - DIM_BLACK),
                self.terminal_background,
            ),
            BRIGHT_FOREGROUND => {
                colors[NamedColor::Foreground].map_or(self.bright_foreground, from_rgb)
            }
            DIM_FOREGROUND => {
                dim_color(self.color_at(colors, FOREGROUND), self.terminal_background)
            }
            _ => unreachable!("terminal palette index {index}"),
        }
    }

    fn resolve(&self, color: Color, colors: &Colors) -> u32 {
        match color {
            Color::Spec(rgb) => from_rgb(rgb),
            Color::Indexed(index) => self.color_at(colors, usize::from(index)),
            Color::Named(name) => self.color_at(colors, name as usize),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fief_core::theme::Appearance;

    #[test]
    fn theme_palettes_meet_their_contrast_targets() {
        let assert_contrast = |appearance, role: &str, fg, bg, minimum| {
            let ratio = contrast_ratio(fg, bg);
            assert!(
                ratio >= minimum,
                "{appearance:?} {role}: #{fg:06x} on #{bg:06x} has contrast {ratio:.3}"
            );
        };

        for appearance in [Appearance::Light, Appearance::Dark] {
            let theme = appearance.theme();
            for bg in [
                theme.chrome,
                theme.tab_strip,
                theme.raised,
                theme.selected,
                theme.terminal_background,
            ] {
                for (role, fg) in [
                    ("text", theme.text),
                    ("text_secondary", theme.text_secondary),
                    ("text_muted", theme.text_muted),
                    ("accent", theme.accent),
                    ("working", theme.working),
                    ("blocked", theme.blocked),
                    ("done", theme.done),
                    ("attention", theme.attention),
                    ("error", theme.error),
                ] {
                    assert_contrast(appearance, role, fg, bg, 4.5);
                }
            }
            assert_contrast(appearance, "on_accent", theme.on_accent, theme.accent, 4.5);
            assert_contrast(
                appearance,
                "floating_border",
                theme.floating_border,
                theme.terminal_background,
                3.0,
            );
            assert_contrast(
                appearance,
                "terminal_foreground",
                theme.terminal_foreground,
                theme.terminal_background,
                7.0,
            );
            assert_contrast(
                appearance,
                "terminal_foreground",
                theme.terminal_foreground,
                theme.selection,
                4.5,
            );
            for index in 0..16 {
                if appearance == Appearance::Light || index != 0 {
                    assert_contrast(
                        appearance,
                        &format!("ANSI {index}"),
                        theme.indexed(index),
                        theme.terminal_background,
                        4.5,
                    );
                }
            }
        }
    }

    #[test]
    fn contrast_ratio_matches_the_terminal_engine() {
        for appearance in [Appearance::Light, Appearance::Dark] {
            let theme = appearance.theme();
            for index in 0..=255 {
                let color = theme.indexed(index);
                for background in [theme.terminal_background, theme.selection] {
                    assert_eq!(
                        contrast_ratio(color, background),
                        to_rgb(color).contrast(to_rgb(background))
                    );
                }
            }
        }
    }

    #[test]
    fn xterm_palette_matches_standard_values() {
        for appearance in [Appearance::Light, Appearance::Dark] {
            let theme = appearance.theme();
            assert_eq!(theme.indexed(16), 0x000000);
            assert_eq!(theme.indexed(21), 0x0000ff);
            assert_eq!(theme.indexed(196), 0xff0000);
            assert_eq!(theme.indexed(231), 0xffffff);
            assert_eq!(theme.indexed(232), 0x080808);
            assert_eq!(theme.indexed(255), 0xeeeeee);
        }
    }

    #[test]
    fn terminal_overrides_take_precedence() {
        let mut colors = Colors::default();
        for appearance in [Appearance::Light, Appearance::Dark] {
            let theme = appearance.theme();
            let background = Color::Named(NamedColor::Background);
            assert_eq!(
                theme.resolve(background, &colors),
                theme.terminal_background
            );
            colors[NamedColor::Background] = Some(Rgb { r: 1, g: 2, b: 3 });
            assert_eq!(theme.resolve(background, &colors), 0x010203);
            colors[NamedColor::Background] = None;
        }
    }
}
