use super::clipboard::Clipboard;
use super::close::CloseRequests;
use super::context_menu::ContextMenu;
use super::drag::DragState;
use super::find::FindRequests;
use super::host_connection::HostConnect;
use super::host_events::HostSessions;
use super::notifications::Notifications;
use super::persistence::LayoutPersistence;
use super::quit::QuitFlow;
use super::rename::RenameEditor;
use super::render::RootRegionView;
use super::title_bar::TitleBar;
use super::{Root, RootRegion};
use crate::{
    actions::ReviewCaches,
    appearance::{self, GlobalAppearance},
    client::ConnectHost,
    platform::NotificationResponse,
    preferences::SettingsGlobal,
    settings::terminal_font_family,
};
use fief_core::protocol::ClientMessage;
use fief_model::workspace::{focus::PaneFocus, persistence::Startup};
use gpui::{App, Context, Window};
use std::{collections::HashMap, rc::Rc};

impl Root {
    pub(crate) fn new(
        startup: Startup,
        connect_host: ConnectHost,
        responses: async_channel::Receiver<NotificationResponse>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let Startup {
            path,
            workspace,
            saving,
            notice,
            recent_folders,
        } = startup;
        let (persistence, saver_errors) = LayoutPersistence::new(path, saving, recent_folders, cx);
        let quit = QuitFlow::default();
        let shared = Rc::new(quit.channel());
        let mut root = Self {
            shared,
            workspace,
            window_visible: window.is_visible(),
            panes: HashMap::new(),
            shown_sessions: HashMap::new(),
            sidebar: crate::sidebar::Sidebar::new(cx),
            pull_requests: Default::default(),
            status_line: RootRegionView::new(RootRegion::StatusLine, cx),
            host_sessions: HostSessions::new(
                cx.global::<SettingsGlobal>().0.keep_awake_while_working,
            ),
            notifications: Notifications::default(),
            closing: CloseRequests::default(),
            pane_focus: PaneFocus::default(),
            dragging: DragState::default(),
            last_response: None,
            status_labels: Default::default(),
            #[cfg(target_os = "macos")]
            disk_space: Default::default(),
            title_bar: TitleBar::default(),
            connection: HostConnect::new(connect_host),
            quit,
            clipboard: Clipboard::default(),
            find_requests: FindRequests::default(),
            notice,
            persistence,
            tab_rename: RenameEditor::default(),
            focus: cx.focus_handle(),
            menu: ContextMenu::new(cx),
            _subscriptions: Vec::new(),
        };
        let ids: Vec<_> = root
            .workspace
            .panes()
            .into_iter()
            .map(|pane| pane.id())
            .collect();
        for id in ids {
            root.add_pane_view(id, window, cx);
        }
        cx.spawn_in(window, async move |this, cx| {
            while let Ok(message) = saver_errors.recv().await {
                if this
                    .update(cx, |root, cx| {
                        root.notice = Some(message);
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
            }
        })
        .detach();
        cx.spawn_in(window, async move |this, cx| {
            while let Ok(response) = responses.recv().await {
                if this
                    .update_in(cx, |root, window, cx| {
                        cx.activate(true);
                        match response {
                            NotificationResponse::Session(session) => {
                                window.activate_window();
                                root.open_notification_session(session, window, cx);
                            }
                            NotificationResponse::ReviewCaches => {
                                window.dispatch_action(Box::new(ReviewCaches), cx);
                            }
                        }
                    })
                    .is_err()
                {
                    return;
                }
            }
        })
        .detach();
        let activation = cx.observe_window_activation(window, |root, window, cx| {
            if window.is_window_active() {
                root.mark_focused_seen(window);
                root.refresh_sidebar_pull_requests(cx);
            } else {
                root.close_context_menu(window, cx);
            }
        });
        root._subscriptions.push(activation);
        let visible_root = cx.weak_entity();
        root._subscriptions
            .push(window.observe_window_visibility(move |_, window, cx| {
                if let Some(root) = visible_root.upgrade() {
                    root.update(cx, |root, cx| {
                        root.window_visible = window.is_visible();
                        root.sync_terminal_visibility(window, cx);
                        if root.window_visible {
                            cx.notify();
                        }
                    });
                }
            }));
        #[cfg(target_os = "macos")]
        root._subscriptions
            .push(cx.observe_self(Self::update_focused_disk_folder));
        let menu_blur = root.observe_context_menu_blur(window, cx);
        root._subscriptions.push(menu_blur);
        let moved = cx.observe_window_bounds(window, |root, window, cx| {
            root.record_window_frame(window, cx);
        });
        root._subscriptions.push(moved);
        let settings = &cx.global::<SettingsGlobal>().0;
        let mut accent = settings.accent;
        let mut refresh_rates = settings.refresh_rates();
        let settings = cx.observe_global::<SettingsGlobal>(move |root, cx| {
            let settings = &cx.global::<SettingsGlobal>().0;
            root.host_sessions
                .set_keep_awake_enabled(settings.keep_awake_while_working, cx);
            let accent_changed = settings.accent != accent;
            accent = settings.accent;
            let rates = settings.refresh_rates();
            if refresh_rates != rates {
                refresh_rates = rates;
                root.shared.send(ClientMessage::SetRefreshRates(rates));
            }
            let terminal_font_family = terminal_font_family(settings, cx.text_system()).to_owned();
            for pane in root.panes.values() {
                pane.terminal.update(cx, |pane, cx| {
                    pane.set_terminal_font_family(&terminal_font_family, cx);
                    if accent_changed {
                        cx.notify();
                    }
                });
            }
            cx.notify();
        });
        root._subscriptions.push(settings);
        let window_appearance = window.observe_window_appearance(|_, cx| appearance::refresh(cx));
        root._subscriptions.push(window_appearance);
        let appearance = cx.observe_global::<GlobalAppearance>(|root, cx| {
            root.shared.send(ClientMessage::SetAppearance(
                cx.global::<GlobalAppearance>().0,
            ));
            for pane in root.panes.values() {
                App::notify(cx, pane.terminal.entity_id());
            }
            cx.notify();
        });
        root._subscriptions.push(appearance);
        let quit = cx.on_app_quit(|root, cx| root.system_quit(cx));
        root._subscriptions.push(quit);
        root.connect(window, cx);
        root
    }
}
