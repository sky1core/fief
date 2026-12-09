use fief_core::protocol::AgentProgram;
use gpui::{AssetSource, Pixels, SharedString, Styled, Svg, svg};
use std::borrow::Cow;

macro_rules! embedded_icons {
    ($($variant:ident => $file:literal),+ $(,)?) => {
        #[derive(Clone, Copy)]
        pub(super) enum Icon {
            $($variant),+
        }

        impl Icon {
            fn path(self) -> &'static str {
                match self {
                    $(Self::$variant => concat!("icons/", $file, ".svg")),+
                }
            }
        }

        impl AssetSource for IconAssets {
            fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
                let bytes: &'static [u8] = match path {
                    $(concat!("icons/", $file, ".svg") =>
                        include_bytes!(concat!("../../../assets/icons/", $file, ".svg")),)+
                    _ => return Ok(None),
                };
                Ok(Some(Cow::Borrowed(bytes)))
            }

            fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
                Ok([$(Icon::$variant.path()),+]
                    .into_iter()
                    .filter(|asset| asset.starts_with(path))
                    .map(SharedString::from)
                    .collect())
            }
        }
    };
}

pub(super) struct IconAssets;

embedded_icons! {
    Plus => "plus",
    Close => "x",
    Columns => "columns-2",
    Rows => "rows-2",
    Maximize => "maximize-2",
    Restore => "minimize-2",
    Minus => "minus",
    ChevronUp => "chevron-up",
    ChevronDown => "chevron-down",
    ChevronRight => "chevron-right",
    Claude => "claude",
    Codex => "openai",
    Shell => "square-terminal",
    GitBranch => "git-branch",
    Folder => "folder",
    PanelLeft => "panel-left",
    PictureInPicture => "picture-in-picture-2",
    FolderGit => "folder-git-2",
    FolderTree => "folder-tree",
    Bot => "bot",
    Gauge => "gauge",
    Clock => "clock",
    Search => "search",
    Check => "check",
    Alert => "circle-alert",
    Error => "circle-x",
    Bell => "bell",
    Square => "square",
}

pub(super) fn agent_icon(program: AgentProgram) -> Icon {
    match program {
        AgentProgram::Claude => Icon::Claude,
        AgentProgram::Codex => Icon::Codex,
    }
}

pub(super) fn icon(icon: Icon, size: Pixels, color: u32) -> Svg {
    svg()
        .path(icon.path())
        .size(size)
        .flex_shrink_0()
        .text_color(crate::theme::hsla(color))
}
