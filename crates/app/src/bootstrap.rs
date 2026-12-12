use crate::actions::{
    CancelTabRename, ClearBuffer, CloseContextMenu, CloseFind, CloseOtherTabs, CloseTab,
    CloseWindow, CommitTabName, Copy, DIRECTIONS, DecreaseFont, Find, FindNext, FindPrevious,
    FocusNext, FocusPane, FocusPrevious, Hide, HideOthers, IncreaseFont, Minimize, MoveDivider,
    MoveTab, NewTab, NextTab, NextWaitingSession, OpenSettings, Paste, PreviousTab, Quit,
    ResetFont, ScrollTerminal, SelectAll, SelectTab, ShowAll, SplitDown, SplitRight,
    ToggleFloatingPane, ToggleFullScreen, ToggleSidebar, ZoomPane,
};
use crate::menus::set_menus;
use crate::{
    appearance,
    client::{self, ConnectHost},
    developer_caches, icons,
    platform::{AppPlatform, NativePlatform, NotificationResponse},
    root::Root,
    settings, text_field, trash_cleanup,
    widgets::{HomeDirectory, home_dir},
};
use fief_core::protocol::{self, ScrollRequest};
use fief_external::{developer_caches::CacheTools, login_account::login_account};
use fief_model::workspace::{
    persistence::{Startup, load_startup},
    tabs::TabIndex,
};
use gpui::{
    App, AppContext, Bounds, Entity, KeyBinding, TitlebarOptions, Window, WindowBounds,
    WindowHandle, WindowOptions, point, px, size,
};
use std::{rc::Rc, sync::Arc};

pub fn run() {
    let (notification_responses, responses) = async_channel::unbounded();
    let (home, state_dir, platform) = match login_account().and_then(|account| {
        let home = account.home;
        let state_dir = protocol::state_dir(&home);
        NativePlatform::new(&state_dir, notification_responses)
            .map(|platform| (home, state_dir, platform))
    }) {
        Ok((home, state_dir, platform)) => (home, state_dir, Rc::new(platform)),
        Err(error) => {
            eprintln!("Fief: {error}");
            std::process::exit(1);
        }
    };
    let application = gpui_platform::application().with_assets(icons::IconAssets);
    let _platform = platform.clone();
    application.run(move |cx: &mut App| {
        cx.set_global(AppPlatform(platform));
        cx.set_global(HomeDirectory(home));
        bind_keys(cx);
        cx.on_action(|_: &OpenSettings, cx| settings::open(cx));
        cx.on_action(|_: &Hide, cx| cx.hide());
        cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
        cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
        let settings_path = state_dir.join("settings.json");
        let (settings, settings_notice) = settings::load(settings_path, home_dir(cx), cx);
        let startup = load_startup(&state_dir, &settings.0.start_folder, settings_notice);
        cx.set_global(settings);
        trash_cleanup::initialize(cx);
        appearance::apply(cx);
        set_menus(startup.recent_folders.folders(), cx);
        let saved = startup.workspace.window.as_ref().and_then(|frame| {
            let display = cx.displays().into_iter().find(|display| {
                display
                    .uuid()
                    .is_ok_and(|uuid| uuid.to_string() == frame.display)
            })?;
            let bounds = crate::geometry::restore_window_bounds(frame, display.bounds().size);
            Some((display.id(), bounds))
        });
        let default_size = size(px(1280.0), px(800.0));
        let (display_id, bounds) = match saved {
            Some((display, Some(bounds))) => (Some(display), bounds),
            Some((display, None)) => (
                Some(display),
                Bounds::centered(Some(display), default_size, cx),
            ),
            None => (None, Bounds::centered(None, default_size, cx)),
        };
        let fullscreen = startup
            .workspace
            .window
            .as_ref()
            .is_some_and(|frame| frame.fullscreen);
        let socket = protocol::socket_path(&state_dir);
        let connect_host: ConnectHost = Arc::new(move |confirmed, appearance, replaced| {
            client::connect(&socket, confirmed, appearance, replaced)
        });
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(if fullscreen {
                    WindowBounds::Fullscreen(bounds)
                } else {
                    WindowBounds::Windowed(bounds)
                }),
                window_min_size: Some(size(px(480.0), px(240.0))),
                show: false,
                display_id,
                titlebar: Some(TitlebarOptions {
                    title: Some("Fief".into()),
                    appears_transparent: true,
                    traffic_light_position: Some(point(px(12.), px(12.))),
                }),
                app_owns_titlebar_drag: true,
                ..Default::default()
            },
            |window, cx| main_view(startup, responses, connect_host, window, cx),
        );
        cx.spawn(async move |cx| {
            let opened = opened.await;
            cx.update(|cx| match opened {
                Ok(main) => {
                    bind_quit(main, cx);
                    developer_caches::initialize(
                        main,
                        CacheTools::for_account(home_dir(cx).to_owned()),
                        cx,
                    );
                    #[cfg(target_os = "macos")]
                    crate::fief_trash::initialize(
                        main,
                        fief_external::fief_trash::TrashStores::new(
                            home_dir(cx).to_owned(),
                            &state_dir,
                        ),
                        cx,
                    );
                    cx.activate(true);
                }
                Err(error) => {
                    eprintln!("Fief: could not open the window: {error}");
                    cx.quit();
                }
            });
        })
        .detach();
    });
}

pub(super) fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-d", SplitRight, Some("Workspace")),
        KeyBinding::new("cmd-shift-d", SplitDown, Some("Workspace")),
        KeyBinding::new("cmd-t", NewTab, Some("Workspace")),
        KeyBinding::new("cmd-w", CloseTab, Some("Workspace")),
        KeyBinding::new("alt-cmd-w", CloseOtherTabs, Some("Workspace")),
        KeyBinding::new("escape", CloseContextMenu, Some("ContextMenu")),
        KeyBinding::new("cmd-}", NextTab, Some("Workspace")),
        KeyBinding::new("cmd-{", PreviousTab, Some("Workspace")),
        KeyBinding::new("ctrl-tab", NextTab, Some("Workspace")),
        KeyBinding::new("ctrl-shift-tab", PreviousTab, Some("Workspace")),
        KeyBinding::new("cmd-9", SelectTab(TabIndex::Last), Some("Workspace")),
        KeyBinding::new("cmd-]", FocusNext, Some("Workspace")),
        KeyBinding::new("cmd-[", FocusPrevious, Some("Workspace")),
        KeyBinding::new("cmd-shift-enter", ZoomPane, Some("Workspace")),
        KeyBinding::new("cmd-shift-u", NextWaitingSession, Some("Workspace")),
        KeyBinding::new("cmd-=", IncreaseFont, Some("Workspace")),
        KeyBinding::new("cmd-+", IncreaseFont, Some("Workspace")),
        KeyBinding::new("cmd--", DecreaseFont, Some("Workspace")),
        KeyBinding::new("cmd-0", ResetFont, Some("Workspace")),
        KeyBinding::new("cmd-c", Copy, Some("Workspace")),
        KeyBinding::new("cmd-v", Paste, Some("Workspace")),
        KeyBinding::new("cmd-a", SelectAll, Some("Workspace")),
        KeyBinding::new("cmd-f", Find, Some("Workspace")),
        KeyBinding::new("cmd-g", FindNext, Some("Workspace")),
        KeyBinding::new("cmd-shift-g", FindPrevious, Some("Workspace")),
        KeyBinding::new("enter", FindNext, Some("Workspace > FindBar > TextField")),
        KeyBinding::new(
            "shift-enter",
            FindPrevious,
            Some("Workspace > FindBar > TextField"),
        ),
        KeyBinding::new("escape", CloseFind, Some("Workspace > FindBar > TextField")),
        KeyBinding::new(
            "enter",
            CommitTabName,
            Some("Workspace > TabRename > TextField"),
        ),
        KeyBinding::new(
            "escape",
            CancelTabRename,
            Some("Workspace > TabRename > TextField"),
        ),
        KeyBinding::new("cmd-k", ClearBuffer, Some("Workspace")),
        KeyBinding::new(
            "cmd-pageup",
            ScrollTerminal(ScrollRequest::PageUp),
            Some("Workspace"),
        ),
        KeyBinding::new(
            "cmd-pagedown",
            ScrollTerminal(ScrollRequest::PageDown),
            Some("Workspace"),
        ),
        KeyBinding::new(
            "cmd-home",
            ScrollTerminal(ScrollRequest::Top),
            Some("Workspace"),
        ),
        KeyBinding::new(
            "cmd-end",
            ScrollTerminal(ScrollRequest::Bottom),
            Some("Workspace"),
        ),
        KeyBinding::new("ctrl-cmd-f", ToggleFullScreen, Some("Workspace")),
        KeyBinding::new("cmd-b", ToggleSidebar, Some("Workspace")),
        KeyBinding::new(
            "alt-cmd-a",
            ToggleFloatingPane,
            Some("Workspace || ContextMenu"),
        ),
        KeyBinding::new(
            "cmd-w",
            CloseWindow,
            Some("Settings || CacheCleanup || FiefTrash"),
        ),
        KeyBinding::new(
            "cmd-c",
            Copy,
            Some("(Settings || CacheCleanup || FiefTrash) > TextField"),
        ),
        KeyBinding::new(
            "cmd-v",
            Paste,
            Some("(Settings || CacheCleanup || FiefTrash) > TextField"),
        ),
        KeyBinding::new(
            "cmd-a",
            SelectAll,
            Some("(Settings || CacheCleanup || FiefTrash) > TextField"),
        ),
        KeyBinding::new("cmd-,", OpenSettings, None),
        KeyBinding::new("cmd-m", Minimize, None),
        KeyBinding::new("cmd-h", Hide, None),
        KeyBinding::new("alt-cmd-h", HideOthers, None),
        KeyBinding::new("cmd-q", Quit, None),
    ]);
    text_field::bind_keys(cx);
    cx.bind_keys(DIRECTIONS.into_iter().flat_map(
        |(direction, [focus, move_tab, move_divider], _)| {
            [
                KeyBinding::new(focus, FocusPane(direction), Some("Workspace")),
                KeyBinding::new(move_tab, MoveTab(direction), Some("Workspace")),
                KeyBinding::new(move_divider, MoveDivider(direction), Some("Workspace")),
            ]
        },
    ));
    cx.bind_keys(
        [
            "cmd-1", "cmd-2", "cmd-3", "cmd-4", "cmd-5", "cmd-6", "cmd-7", "cmd-8",
        ]
        .into_iter()
        .enumerate()
        .map(|(index, key)| {
            KeyBinding::new(key, SelectTab(TabIndex::At(index)), Some("Workspace"))
        }),
    );
}

pub(super) fn main_view(
    startup: Startup,
    responses: async_channel::Receiver<NotificationResponse>,
    connect_host: ConnectHost,
    window: &mut Window,
    cx: &mut App,
) -> Entity<Root> {
    let root = cx.new(|cx| Root::new(startup, connect_host, responses, window, cx));
    let closing = root.downgrade();
    window.on_window_should_close(cx, move |window, cx| {
        let _ = closing.update(cx, |root, cx| root.request_quit(window, cx));
        false
    });
    let focus = root.update(cx, |root, cx| root.focused_terminal_handle(cx));
    match focus {
        Some(focus) => window.focus(&focus, cx),
        None => window.focus(&root.read(cx).workspace_focus_handle(), cx),
    }
    window.activate_window();
    root
}

pub(super) fn bind_quit(main: WindowHandle<Root>, cx: &mut App) {
    cx.on_action(move |_: &Quit, cx| {
        cx.defer(move |cx| {
            let _ = main.update(cx, |root, window, cx| root.request_quit(window, cx));
        });
    });
}
