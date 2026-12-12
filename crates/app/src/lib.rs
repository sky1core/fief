mod actions;
mod appearance;
pub mod bootstrap;
mod cleanup_controls;
mod client;
mod developer_caches;
#[cfg(target_os = "macos")]
mod fief_trash;
mod geometry;
mod icons;
mod input;
mod menus;
mod pane_view;
mod platform;
mod preferences;
mod root;
mod scrollbar;
mod settings;
mod sidebar;
mod terminal_view;
mod text_field;
mod theme;
mod trash_cleanup;
mod widgets;
mod working_spinner;
mod workspace_saver;

#[cfg(test)]
mod gui_tests;
