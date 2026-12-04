use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Appearance {
    Light,
    Dark,
}

impl Appearance {
    pub const fn theme(self) -> &'static Theme {
        AccentPalette::BLUE.theme(self)
    }
}

pub struct AccentPalette {
    dark: Theme,
    light: Theme,
}

impl AccentPalette {
    pub const BLUE: Self = Self {
        dark: DARK,
        light: LIGHT,
    };
    pub const PURPLE: Self = Self::new(0xb49aff, 0x6938b8);
    pub const PINK: Self = Self::new(0xf093c1, 0xa52e70);
    pub const RED: Self = Self::new(0xff8985, 0xb32632);
    pub const ORANGE: Self = Self::new(0xfcb17a, 0xa74710);
    pub const YELLOW: Self = Self::new(0xe8c766, 0x785c00);
    pub const GREEN: Self = Self::new(0x77ca8c, 0x226a3c);
    pub const GRAPHITE: Self = Self::new(0xaeb6c2, 0x535b67);

    const fn new(dark: u32, light: u32) -> Self {
        Self {
            dark: Theme {
                accent: dark,
                ..DARK
            },
            light: Theme {
                accent: light,
                ..LIGHT
            },
        }
    }

    pub const fn theme(&self, appearance: Appearance) -> &Theme {
        match appearance {
            Appearance::Dark => &self.dark,
            Appearance::Light => &self.light,
        }
    }
}

pub struct Theme {
    pub terminal_background: u32,
    pub terminal_foreground: u32,
    pub cursor: u32,
    pub selection: u32,
    pub chrome: u32,
    pub tab_strip: u32,
    pub raised: u32,
    pub selected: u32,
    pub border: u32,
    pub border_strong: u32,
    pub floating_border: u32,
    pub text: u32,
    pub text_secondary: u32,
    pub text_muted: u32,
    pub accent: u32,
    pub on_accent: u32,
    pub working: u32,
    pub blocked: u32,
    pub done: u32,
    pub attention: u32,
    pub error: u32,
    pub error_surface: u32,
    pub notice_surface: u32,
    pub shadow: u32,
    pub tab_edge_shadow_opacity: f32,
    pub floating_shadow_opacity: f32,
    pub floating_contact_shadow_opacity: f32,
    pub bright_foreground: u32,
    ansi: [u32; 16],
}

const DARK: Theme = Theme {
    terminal_background: 0x1d1f24,
    terminal_foreground: 0xdcdfe4,
    cursor: 0xe8e8e8,
    selection: 0x364260,
    chrome: 0x16181d,
    tab_strip: 0x0f1114,
    raised: 0x262a32,
    selected: 0x2f343f,
    border: 0x2e323b,
    border_strong: 0x434956,
    floating_border: 0x646e7f,
    text: 0xe6e8ec,
    text_secondary: 0xb3b8c2,
    text_muted: 0x9aa0ab,
    accent: 0x61afef,
    on_accent: 0x0f1115,
    working: 0x61afef,
    blocked: 0xe5a050,
    done: 0x98c379,
    attention: 0xd08ae4,
    error: 0xf0858d,
    error_surface: 0x3a2326,
    notice_surface: 0x2a2f3a,
    shadow: 0x000000,
    tab_edge_shadow_opacity: 0.80,
    floating_shadow_opacity: 0.80,
    floating_contact_shadow_opacity: 0.60,
    bright_foreground: 0xffffff,
    ansi: [
        0x3f4451, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xc8ccd4, 0x868c98,
        0xff7b86, 0xb4e08f, 0xffd68a, 0x82c4ff, 0xda98ef, 0x70d1dd, 0xffffff,
    ],
};

const LIGHT: Theme = Theme {
    terminal_background: 0xffffff,
    terminal_foreground: 0x1f2328,
    cursor: 0x1f2328,
    selection: 0xb6d5fb,
    chrome: 0xf4f5f7,
    tab_strip: 0xe4e7ec,
    raised: 0xe9ebef,
    selected: 0xe1e5ec,
    border: 0xd8dce3,
    border_strong: 0xb9c0cb,
    floating_border: 0x87919f,
    text: 0x1f2328,
    text_secondary: 0x474e58,
    text_muted: 0x57606a,
    accent: 0x0a5cc5,
    on_accent: 0xffffff,
    working: 0x0a5cc5,
    blocked: 0x855600,
    done: 0x156c2d,
    attention: 0x7340cf,
    error: 0xc01e2a,
    error_surface: 0xfdecee,
    notice_surface: 0xe7eefb,
    shadow: 0x000000,
    tab_edge_shadow_opacity: 0.28,
    floating_shadow_opacity: 0.28,
    floating_contact_shadow_opacity: 0.12,
    bright_foreground: 0x000000,
    ansi: [
        0x24292f, 0xcf222e, 0x116329, 0x7d4e00, 0x0969da, 0x8250df, 0x1b7c83, 0x636c76, 0x57606a,
        0xa40e26, 0x1a7f37, 0x9a6700, 0x0550ae, 0x6639ba, 0x0e6b72, 0x6e7781,
    ],
};

pub const MIN_TEXT_CONTRAST: f64 = 4.5;

fn luminance(color: u32) -> f64 {
    let channel = |shift: u32| {
        let channel = f64::from((color >> shift) as u8) / 255.;
        if channel <= 0.03928 {
            channel / 12.92
        } else {
            f64::powf((channel + 0.055) / 1.055, 2.4)
        }
    };
    0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
}

pub fn contrast_ratio(foreground: u32, background: u32) -> f64 {
    let foreground = luminance(foreground);
    let background = luminance(background);
    let (darker, lighter) = if foreground > background {
        (background, foreground)
    } else {
        (foreground, background)
    };
    (lighter + 0.05) / (darker + 0.05)
}

impl Theme {
    pub fn indexed(&self, index: u8) -> u32 {
        let index = usize::from(index);
        match index {
            0..16 => self.ansi[index],
            16..232 => {
                let index = index - 16;
                let level = |value: usize| {
                    if value == 0 {
                        0
                    } else {
                        (value * 40 + 55) as u32
                    }
                };
                (level(index / 36) << 16) | (level((index / 6) % 6) << 8) | level(index % 6)
            }
            _ => {
                let level = ((index - 232) * 10 + 8) as u32;
                (level << 16) | (level << 8) | level
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accent_presets_contrast_with_their_text_and_surrounding_surfaces() {
        for palette in [
            AccentPalette::BLUE,
            AccentPalette::PURPLE,
            AccentPalette::PINK,
            AccentPalette::RED,
            AccentPalette::ORANGE,
            AccentPalette::YELLOW,
            AccentPalette::GREEN,
            AccentPalette::GRAPHITE,
        ] {
            for appearance in [Appearance::Dark, Appearance::Light] {
                let theme = palette.theme(appearance);
                assert!(
                    contrast_ratio(theme.on_accent, theme.accent) >= MIN_TEXT_CONTRAST,
                    "{appearance:?} text on #{:06x}",
                    theme.accent
                );
                for surface in [
                    theme.terminal_background,
                    theme.chrome,
                    theme.tab_strip,
                    theme.raised,
                    theme.selected,
                ] {
                    assert!(
                        contrast_ratio(theme.accent, surface) >= 3.0,
                        "{appearance:?} accent #{:06x} on #{surface:06x}",
                        theme.accent
                    );
                }
            }
        }
    }
}
