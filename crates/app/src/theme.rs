use fief_core::theme::Theme;

pub(crate) fn popover_shadow(theme: &Theme) -> Vec<gpui::BoxShadow> {
    use gpui::{BoxShadow, px};

    vec![BoxShadow::new(px(0.), px(4.), hsla(theme.shadow).opacity(0.18)).blur_radius(px(12.))]
}

pub(crate) fn floating_shadow(theme: &Theme) -> Vec<gpui::BoxShadow> {
    use gpui::{BoxShadow, px};

    vec![
        BoxShadow::new(
            px(0.),
            px(12.),
            hsla(theme.shadow).opacity(theme.floating_shadow_opacity),
        )
        .blur_radius(px(32.)),
        BoxShadow::new(
            px(0.),
            px(1.),
            hsla(theme.shadow).opacity(theme.floating_contact_shadow_opacity),
        )
        .blur_radius(px(3.)),
    ]
}

pub(crate) fn hsla(color: u32) -> gpui::Hsla {
    gpui::rgb(color).into()
}
