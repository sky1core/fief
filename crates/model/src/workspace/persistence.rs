use super::{
    MAX_FONT_SIZE, MIN_FONT_SIZE, WORKSPACE_VERSION, WindowFrame, Workspace,
    focus::ZoomedPane,
    restore::Restore,
    sidebar::{DEFAULT_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH, MIN_SIDEBAR_WIDTH},
    split::{Axis, Node},
    tabs::{Pane, PaneId, Tab, TabId, TabState, new_session_id},
};
use crate::{recent_folders::RecentFolders, stored};
use fief_core::protocol::SessionId;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
    thread,
};

#[derive(Deserialize)]
struct LegacyWorkspace {
    root: Option<LegacyNode>,
    focused: Option<PaneId>,
    font_size: f32,
    sidebar_visible: bool,
    next_pane: u64,
    window: Option<WindowFrame>,
}

#[derive(Deserialize)]
enum LegacyNode {
    Pane {
        id: PaneId,
        project: Option<PathBuf>,
        session: Option<SessionId>,
        restore: Option<Restore>,
    },
    Split {
        axis: Axis,
        ratio: f32,
        first: Box<LegacyNode>,
        second: Box<LegacyNode>,
    },
}

impl LegacyWorkspace {
    fn migrate(self) -> Workspace {
        let mut next_tab = 1;
        let root = self.root.map(|node| node.migrate(&mut next_tab));
        Workspace {
            version: WORKSPACE_VERSION,
            root,
            floating: None,
            zoomed: ZoomedPane::default(),
            focused: self.focused,
            font_size: self.font_size,
            sidebar_visible: self.sidebar_visible,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            sidebar: Default::default(),
            next_pane: self.next_pane,
            next_tab,
            window: self.window,
        }
    }
}

impl LegacyNode {
    fn migrate(self, next_tab: &mut u64) -> Node {
        match self {
            Self::Pane {
                id,
                project,
                session,
                restore,
            } => {
                let active = TabId(*next_tab);
                *next_tab += 1;
                Node::Pane(Pane::with_tab(
                    id,
                    Tab::new(
                        active,
                        session.unwrap_or_else(new_session_id),
                        restore.or_else(|| project.map(Restore::shell_in)),
                        TabState::Live,
                    ),
                ))
            }
            Self::Split {
                axis,
                ratio,
                first,
                second,
            } => Node::from_stored_split(
                axis,
                ratio,
                first.migrate(next_tab),
                second.migrate(next_tab),
            ),
        }
    }
}

fn migrate_resume_folder(restore: &mut Value) {
    if let Some(cwd) = restore.get("cwd").cloned()
        && let Some(resume) = restore.get_mut("resume").and_then(Value::as_object_mut)
    {
        resume.entry("cwd").or_insert(cwd);
    }
}

fn migrate_resume_folders(node: &mut Value, version: u32) {
    if let Some(pane) = node.get_mut("Pane") {
        if version == 1 {
            if let Some(restore) = pane.get_mut("restore") {
                migrate_resume_folder(restore);
            }
        } else if let Some(tabs) = pane.get_mut("tabs").and_then(Value::as_array_mut) {
            for tab in tabs {
                if let Some(restore) = tab.get_mut("restore") {
                    migrate_resume_folder(restore);
                }
            }
        }
    } else if let Some(split) = node.get_mut("Split") {
        for side in ["first", "second"] {
            if let Some(child) = split.get_mut(side) {
                migrate_resume_folders(child, version);
            }
        }
    }
}

fn json_nesting(bytes: &[u8]) -> usize {
    let (mut depth, mut deepest) = (0usize, 0);
    let (mut in_string, mut escaped) = (false, false);
    for &byte in bytes {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
        } else {
            match byte {
                b'"' => in_string = true,
                b'{' | b'[' => {
                    depth += 1;
                    deepest = deepest.max(depth);
                }
                b'}' | b']' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    deepest
}

pub(super) fn decode(bytes: &[u8]) -> Result<Workspace, String> {
    #[derive(Deserialize)]
    struct Version {
        version: u32,
    }
    const SERDE_JSON_DEFAULT_DEPTH: usize = 128;
    const STACK_BYTES_PER_LEVEL: usize = 16 * 1024;
    if bytes
        .iter()
        .copied()
        .find(|byte| !byte.is_ascii_whitespace())
        != Some(b'{')
    {
        return Err("a saved layout must be a JSON object".into());
    }
    let Version { version } = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    if !(1..=WORKSPACE_VERSION).contains(&version) {
        return Err(format!("unsupported workspace version {version}"));
    }
    let depth = json_nesting(bytes);
    if depth < SERDE_JSON_DEFAULT_DEPTH {
        return decode_layout(bytes, version);
    }
    let stack_size = depth
        .checked_mul(STACK_BYTES_PER_LEVEL)
        .ok_or("the saved layout is too large to allocate parsing stack space")?;
    thread::scope(|scope| {
        thread::Builder::new()
            .name("layout-decode".into())
            .stack_size(stack_size)
            .spawn_scoped(scope, || decode_layout(bytes, version))
            .map_err(|error| format!("could not start the layout decoder: {error}"))?
            .join()
            .map_err(|_| "the layout decoder panicked".to_owned())?
    })
}

fn deserialize_layout<T: DeserializeOwned>(bytes: &[u8]) -> serde_json::Result<T> {
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    deserializer.disable_recursion_limit();
    let layout = T::deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(layout)
}

fn decode_layout(bytes: &[u8], version: u32) -> Result<Workspace, String> {
    let parse_error = |error: serde_json::Error| error.to_string();
    let mut workspace: Workspace = if version == WORKSPACE_VERSION {
        deserialize_layout(bytes).map_err(parse_error)?
    } else {
        let mut layout: Value = deserialize_layout(bytes).map_err(parse_error)?;
        if version < 3
            && let Some(root) = layout.get_mut("root")
        {
            migrate_resume_folders(root, version);
        }
        if version == 1 {
            serde_json::from_value::<LegacyWorkspace>(layout)
                .map_err(parse_error)?
                .migrate()
        } else {
            layout["sidebar_width"] = DEFAULT_SIDEBAR_WIDTH.into();
            serde_json::from_value(layout).map_err(parse_error)?
        }
    };
    workspace.version = WORKSPACE_VERSION;
    workspace.validate()?;
    if version < 4 {
        workspace.for_each_tab_mut(|tab| {
            if let Some(restore) = tab.restore.as_mut() {
                restore.unconfirm_codex();
            }
        });
    }
    Ok(workspace)
}

pub(super) fn load(path: &Path) -> io::Result<stored::Loaded<Workspace>> {
    stored::load_with(path, decode)
}

pub struct Startup {
    pub path: PathBuf,
    pub workspace: Workspace,
    pub saving: bool,
    pub notice: Option<String>,
    pub recent_folders: RecentFolders,
}

pub fn load_startup(
    state_dir: &Path,
    start_folder: &Path,
    settings_notice: Option<String>,
) -> Startup {
    let path = state_dir.join("workspace.json");
    let mut notice = None;
    let (workspace, saving) = match load(&path) {
        Ok(stored::Loaded::Saved(workspace)) => (workspace, true),
        Ok(stored::Loaded::Missing) => (Workspace::new(start_folder.to_owned()), true),
        Ok(stored::Loaded::Invalid { reason, moved_to }) => {
            notice = Some(format!(
                "The saved layout could not be read ({reason}). It was moved to {} and a new layout was started.",
                moved_to.display()
            ));
            (Workspace::new(start_folder.to_owned()), true)
        }
        Err(error) => {
            notice = Some(format!(
                "The saved layout at {} could not be read: {error}. A new layout was started. \
                 Layout changes will not be saved during this run.",
                path.display()
            ));
            (Workspace::new(start_folder.to_owned()), false)
        }
    };
    let (recent_folders, recent_notice) =
        RecentFolders::load(path.with_file_name("recent_folders.json"));
    let notice = [notice, recent_notice, settings_notice]
        .into_iter()
        .flatten()
        .reduce(|first, second| format!("{first} {second}"));
    Startup {
        path,
        workspace,
        saving,
        notice,
        recent_folders,
    }
}

impl Workspace {
    pub(super) fn validate(&self) -> Result<(), String> {
        if self.version != WORKSPACE_VERSION {
            return Err(format!("unsupported workspace version {}", self.version));
        }
        if !(MIN_FONT_SIZE..=MAX_FONT_SIZE).contains(&self.font_size) {
            return Err(format!(
                "font size {} is outside {MIN_FONT_SIZE}..={MAX_FONT_SIZE}",
                self.font_size
            ));
        }
        if !(MIN_SIDEBAR_WIDTH..=MAX_SIDEBAR_WIDTH).contains(&self.sidebar_width) {
            return Err(format!("invalid sidebar width {}", self.sidebar_width));
        }
        let panes = self.panes();
        let mut ids: Vec<u64> = panes.iter().map(|pane| pane.id().0).collect();
        ids.sort_unstable();
        if ids.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err("duplicate pane ids".into());
        }
        if ids.last().is_some_and(|max| *max >= self.next_pane) {
            return Err("pane id counter is behind existing panes".into());
        }
        if let Some(floating) = &self.floating {
            if !floating.frame().is_valid() {
                return Err("invalid floating pane frame".into());
            }
            match (&self.root, floating.split_focus()) {
                (None, None) => {}
                (Some(root), Some(id)) if root.find(id).is_some() => {}
                _ => return Err("floating pane's split focus does not exist".into()),
            }
        }
        match self.focused {
            None if self.root.is_none() => {}
            Some(id)
                if self.floating.as_ref().is_some_and(|floating| {
                    floating.is_visible() && floating.pane().id() == id
                }) => {}
            Some(id)
                if self
                    .root
                    .as_ref()
                    .is_some_and(|root| root.find(id).is_some()) => {}
            _ => return Err("focused pane does not exist".into()),
        }
        let mut tab_ids = HashSet::new();
        let mut sessions = HashSet::new();
        for pane in panes {
            pane.validate_tabs()?;
            for tab in pane.tabs() {
                if !tab_ids.insert(tab.id()) {
                    return Err("duplicate tab ids".into());
                }
                if tab.id().0 >= self.next_tab {
                    return Err("tab id counter is behind existing tabs".into());
                }
                if !sessions.insert(&tab.session) {
                    return Err("duplicate session ids".into());
                }
                if let Some(restore) = &tab.restore
                    && !restore.cwd.is_absolute()
                {
                    return Err(format!(
                        "tab working directory is not absolute: {}",
                        restore.cwd.display()
                    ));
                }
                if let Some(resume) = tab
                    .restore
                    .as_ref()
                    .and_then(|restore| restore.resume.as_ref())
                    && !resume.cwd.is_absolute()
                {
                    return Err(format!(
                        "resume working directory is not absolute: {}",
                        resume.cwd.display()
                    ));
                }
            }
        }
        if let Some(root) = &self.root {
            root.validate()?;
        }
        if let Some(frame) = &self.window
            && !([frame.x, frame.y].iter().all(|value| value.is_finite())
                && [frame.width, frame.height]
                    .iter()
                    .all(|value| value.is_finite() && *value > 0.0))
        {
            return Err("window frame is not a finite positive rectangle".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{geometry::size, stored::Loaded};
    use fief_core::protocol::Resume;
    use std::fs;

    #[test]
    fn deeply_nested_splits_survive_saving_and_startup() {
        let path = std::env::temp_dir().join(format!("fief-layout-{}", uuid::Uuid::new_v4()));
        let mut workspace = Workspace::new("/tmp/a".into());
        for axis in [Axis::Horizontal, Axis::Vertical]
            .into_iter()
            .cycle()
            .take(256)
        {
            workspace
                .split(workspace.focused().unwrap(), axis, "/tmp/b".into())
                .unwrap();
        }
        stored::save(&path.join("workspace.json"), &workspace).unwrap();
        let startup = load_startup(&path, Path::new("/tmp/start"), None);
        fs::remove_dir_all(path).unwrap();
        assert_eq!(startup.notice, None);
        assert_eq!(startup.workspace.panes().len(), 257);
        assert_eq!(startup.workspace.focused(), workspace.focused());
        assert!(
            serde_json::to_vec(&startup.workspace).unwrap()
                == serde_json::to_vec(&workspace).unwrap(),
            "the restored layout differs from the stored layout"
        );
    }

    #[test]
    fn startup_moves_aside_an_invalid_layout_with_thousands_of_splits() {
        let dir = std::env::temp_dir().join(format!("fief-layout-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let pane = r#"{"Pane":{"id":1,"active":1,"tabs":[{"id":1,"session":"tab"}]}}"#;
        let split =
            format!(r#"{{"Split":{{"axis":"Horizontal","ratio":0.5,"first":{pane},"second":"#);
        let layout = format!(
            r#"{{"version":{WORKSPACE_VERSION},"focused":1,"font_size":13,"sidebar_visible":false,"sidebar_width":240,"next_pane":2,"next_tab":2,"root":{}{pane}{}}}"#,
            split.repeat(8192),
            "}}".repeat(8192),
        );
        let path = dir.join("workspace.json");
        fs::write(&path, layout).unwrap();
        let startup = load_startup(&dir, Path::new("/tmp/start"), None);
        let moved = !path.exists();
        fs::remove_dir_all(dir).unwrap();
        let notice = startup.notice.unwrap();
        assert!(notice.contains("duplicate pane ids"), "{notice}");
        assert!(moved);
        assert_eq!(startup.workspace.panes().len(), 1);
    }

    #[test]
    fn validation_rejects_inconsistent_tabs() {
        let mut original = Workspace::new("/tmp/a".into());
        let first = original.focused().unwrap();
        let second = original
            .split(first, Axis::Horizontal, "/tmp/b".into())
            .unwrap();
        let original_tab = original.pane(first).unwrap().active_tab();
        let original_tab_id = original_tab.id().0;
        let serialized = serde_json::to_value(&original).unwrap();
        let decode = |layout: Value| super::decode(&serde_json::to_vec(&layout).unwrap());
        fn pane(layout: &mut Value) -> &mut Value {
            &mut layout["root"]["Split"]["second"]["Pane"]
        }

        let mut invalid = serialized.clone();
        pane(&mut invalid)["tabs"] = serde_json::json!([]);
        assert!(decode(invalid).is_err());

        let mut invalid = serialized.clone();
        pane(&mut invalid)["active"] = Value::from(original_tab_id);
        assert!(decode(invalid).is_err());

        let mut invalid = serialized.clone();
        pane(&mut invalid)["active"] = Value::from(original_tab_id);
        pane(&mut invalid)["tabs"][0]["id"] = Value::from(original_tab_id);
        assert!(decode(invalid).is_err());

        let mut invalid = serialized.clone();
        invalid["next_tab"] = serde_json::json!(original.pane(second).unwrap().active_id());
        assert!(decode(invalid).is_err());

        let mut invalid = serialized.clone();
        pane(&mut invalid)["tabs"][0]["session"] = serde_json::json!(original_tab.session);
        assert!(decode(invalid).is_err());

        let mut invalid = serialized;
        pane(&mut invalid)["tabs"][0]["restore"] =
            serde_json::json!(Restore::shell_in("relative".into()));
        assert!(decode(invalid).is_err());
    }

    #[test]
    fn version_one_panes_migrate_to_one_tab_each() {
        let layout = br#"{"version":1,"root":{"Split":{"axis":"Horizontal","ratio":0.4,
            "first":{"Pane":{"id":1,"project":"/tmp/a","session":"s"}},
            "second":{"Pane":{"id":2,"project":"/tmp/older","restore":{"cwd":"/tmp/b","resume":null}}}}},
            "focused":2,"font_size":14.0,"sidebar_visible":false,"next_pane":3}"#;
        let migrated = decode(layout).unwrap();
        assert_eq!(migrated.version, WORKSPACE_VERSION);
        assert_eq!(migrated.focused(), Some(PaneId(2)));
        assert_eq!(migrated.font_size, 14.0);
        assert!(!migrated.sidebar_visible);
        assert_eq!(migrated.window, None);
        let tabs: Vec<_> = migrated.tabs().map(|(_, tab)| tab).collect();
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs[0].session, SessionId("s".into()));
        assert_eq!(tabs[0].restore, Some(Restore::shell_in("/tmp/a".into())));
        assert!(uuid::Uuid::parse_str(&tabs[1].session.0).is_ok());
        assert_eq!(tabs[1].restore, Some(Restore::shell_in("/tmp/b".into())));
        assert_eq!(migrated.focused_tab(), Some(tabs[1]));
        assert_eq!(
            decode(&serde_json::to_vec(&migrated).unwrap()).unwrap(),
            migrated,
        );
    }

    #[test]
    fn old_codex_restores_use_the_picker_and_new_ids_survive_loading() {
        let mut layout = serde_json::to_value(Workspace::new("/tmp/project".into())).unwrap();
        let mut load = |version: u32, line: &str, submit: bool| {
            layout["version"] = version.into();
            layout["root"]["Pane"]["tabs"][0]["restore"]["resume"] = serde_json::json!({
                "line": line, "submit": submit, "cwd": "/tmp/project"
            });
            decode(&serde_json::to_vec(&layout).unwrap())
                .unwrap()
                .focused_tab()
                .unwrap()
                .restore
                .clone()
                .unwrap()
                .resume
                .unwrap()
        };
        let current = load(WORKSPACE_VERSION, "codex resume B --model M", true);
        assert_eq!(current.line, "codex resume B --model M");
        assert!(current.submit);

        for submit in [true, false] {
            let legacy = load(
                3,
                "codex resume B --model M 'a prompt' --image shot.png",
                submit,
            );
            assert_eq!(legacy.line, "codex resume --model M");
            assert!(legacy.submit);

            let claude = load(3, "claude --resume B", submit);
            assert_eq!(claude.line, "claude --resume B");
            assert_eq!(claude.submit, submit);
        }
    }

    #[test]
    fn old_restore_commands_use_their_tabs_working_directory() {
        let v1 = br#"{"version":1,"root":{"Pane":{"id":1,"project":"/tmp/project","session":"s",
            "restore":{"cwd":"/tmp/old","resume":{"line":"sleep 30","submit":false}}}},
            "focused":1,"font_size":14.0,"sidebar_visible":false,"next_pane":2}"#;
        let v2 = br#"{"version":2,"root":{"Pane":{"id":1,"active":1,"tabs":[{"id":1,"session":"s",
            "restore":{"cwd":"/tmp/old","resume":{"line":"sleep 30","submit":false}}}]}},
            "focused":1,"font_size":14.0,"sidebar_visible":false,"next_pane":2,"next_tab":2}"#;
        for bytes in [v1.as_slice(), v2.as_slice()] {
            let workspace = decode(bytes).unwrap();
            let tab = workspace.focused_tab().unwrap();
            assert_eq!(
                tab.restore,
                Some(Restore {
                    cwd: "/tmp/old".into(),
                    resume: Some(Resume {
                        line: "sleep 30".into(),
                        submit: false,
                        cwd: "/tmp/old".into(),
                        program_name: None,
                    }),
                })
            );
        }
    }

    #[test]
    fn sidebar_width_round_trips_with_the_layout() {
        let mut workspace = Workspace::new("/tmp/project".into());
        let mut drag = workspace.begin_sidebar_resize();
        assert_eq!(
            workspace.resize_sidebar(&mut drag, 70.0, 1200.0),
            Some(true)
        );
        let restored = decode(&serde_json::to_vec(&workspace).unwrap()).unwrap();
        assert_eq!(restored.sidebar_width(1200.0), 310.0);
        assert_eq!(
            serde_json::to_value(restored).unwrap(),
            serde_json::to_value(workspace).unwrap()
        );
    }

    #[test]
    fn version_four_layouts_migrate_to_a_required_sidebar_width() {
        let mut layout = serde_json::to_value(Workspace::new("/tmp/project".into())).unwrap();
        layout["version"] = 4.into();
        layout.as_object_mut().unwrap().remove("sidebar_width");
        layout["root"]["Pane"]["tabs"][0]["restore"]["resume"] = serde_json::json!({
            "line": "codex resume B --model M", "submit": true, "cwd": "/tmp/project",
            "program_name": null
        });
        let restored = decode(&serde_json::to_vec(&layout).unwrap()).unwrap();
        let mut current = serde_json::to_value(restored).unwrap();
        assert_eq!(current["sidebar_width"], 240.0);
        assert_eq!(current["version"], WORKSPACE_VERSION);
        assert_eq!(current["root"], layout["root"]);
        let mut invalid = current.clone();
        invalid["sidebar_width"] = 0.into();
        assert!(
            decode(&serde_json::to_vec(&invalid).unwrap())
                .unwrap_err()
                .contains("invalid sidebar width")
        );
        current.as_object_mut().unwrap().remove("sidebar_width");
        let error = decode(&serde_json::to_vec(&current).unwrap()).unwrap_err();
        assert!(error.contains("missing field `sidebar_width`"), "{error}");
    }

    #[test]
    fn version_three_layouts_can_omit_tab_names_and_floating_pane() {
        let layout = br#"{"version":3,"root":{"Pane":{"id":1,"active":1,
            "tabs":[{"id":1,"session":"s","restore":{"cwd":"/tmp/a","resume":null}}]}},
            "focused":1,"font_size":13.0,"sidebar_visible":true,"next_pane":2,"next_tab":2}"#;
        let restored = decode(layout).unwrap();
        assert_eq!(restored.version, WORKSPACE_VERSION);
        assert_eq!(restored.floating, None);
        assert_eq!(restored.focused_tab().unwrap().name, None);
    }

    #[test]
    fn window_frames_saved_without_the_full_screen_state_load_as_windowed() {
        let layout = br#"{"version":3,"root":{"Pane":{"id":1,"active":1,
            "tabs":[{"id":1,"session":"s","restore":{"cwd":"/tmp/a","resume":null}}]}},
            "focused":1,"font_size":13.0,"sidebar_visible":true,"next_pane":2,"next_tab":2,
            "window":{"display":"d","x":10.0,"y":20.0,"width":800.0,"height":600.0}}"#;
        let restored = decode(layout).unwrap();
        assert!(!restored.window.unwrap().fullscreen);
    }

    #[test]
    fn layouts_written_without_saved_program_names_load_the_resume_line() {
        let layout = br#"{"version":3,"root":{"Pane":{"id":1,"active":1,
            "tabs":[{"id":1,"session":"s","restore":{"cwd":"/work","resume":{
                "line":"claude --resume","submit":true,"cwd":"/command"}}}]}},
            "focused":1,"font_size":13.0,"sidebar_visible":true,"next_pane":2,"next_tab":2}"#;
        let restored = decode(layout).unwrap();
        assert_eq!(
            restored.focused_tab().unwrap().restore,
            Some(Restore {
                cwd: "/work".into(),
                resume: Some(Resume {
                    line: "claude --resume".into(),
                    submit: true,
                    cwd: "/command".into(),
                    program_name: None,
                }),
            }),
        );
    }

    #[test]
    fn floating_layout_round_trips_and_validates_shared_ids() {
        let mut workspace = Workspace::new("/tmp/split".into());
        workspace.toggle_floating(|| "/tmp/float".into(), size(1000.0, 800.0));
        let floating = workspace.focused().unwrap();
        let active = workspace.focused_tab().unwrap().id();
        workspace.rename_tab(active, "임시 셸");
        for pane in [PaneId(1), floating] {
            let session = workspace.pane(pane).unwrap().active_tab().session.clone();
            workspace.begin_waiting_tabs(pane, |_, _| {});
            assert_eq!(
                workspace.complete_tab_creation(&session, Ok(())),
                Some(pane)
            );
        }
        let round_trip = |workspace: &Workspace| decode(&serde_json::to_vec(workspace).unwrap());
        let normal = workspace.clone();
        workspace.toggle_zoom(floating);
        assert_eq!(round_trip(&workspace).unwrap(), normal);
        let mut hidden = workspace.clone();
        hidden.hide_floating();
        assert_eq!(round_trip(&hidden).unwrap(), hidden);
        assert_eq!(hidden.tab_location(active), Some((floating, 0)));
        let session = &hidden.pane(floating).unwrap().active_tab().session;
        assert_eq!(hidden.find_session(session), Some((floating, active)));
        assert_eq!(hidden.tabs().count(), 2);

        let serialized = serde_json::to_value(&hidden).unwrap();
        let decode = |layout: Value| super::decode(&serde_json::to_vec(&layout).unwrap());

        let mut duplicate = serialized.clone();
        duplicate["floating"]["pane"]["id"] = Value::from(1);
        assert_eq!(decode(duplicate).unwrap_err(), "duplicate pane ids");

        let mut duplicate = serialized.clone();
        let pane = &mut duplicate["floating"]["pane"];
        pane["active"] = Value::from(1);
        pane["tabs"][0]["id"] = Value::from(1);
        assert_eq!(decode(duplicate).unwrap_err(), "duplicate tab ids");

        let mut duplicate = serialized.clone();
        duplicate["floating"]["pane"]["tabs"][0]["session"] =
            serde_json::json!(hidden.pane(PaneId(1)).unwrap().active_tab().session);
        assert_eq!(decode(duplicate).unwrap_err(), "duplicate session ids");

        let mut invalid = serialized;
        invalid["floating"]["frame"]["x"] = Value::from(1.01);
        assert_eq!(decode(invalid).unwrap_err(), "invalid floating pane frame");
    }

    #[test]
    fn invalid_file_is_moved_aside_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("fief-ws-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("workspace.json");
        fs::write(&path, b"{not json").unwrap();
        let Loaded::Invalid { moved_to, .. } = load(&path).unwrap() else {
            panic!("expected invalid")
        };
        assert!(!path.exists());
        assert_eq!(fs::read(&moved_to).unwrap(), b"{not json");

        let mut workspace = Workspace::new("/tmp/a".into());
        let pane = workspace.focused().unwrap();
        let initial = workspace.focused_tab().unwrap().id();
        let session = SessionId("s".into());
        let restore = Restore {
            cwd: PathBuf::from("/tmp/a/sub"),
            resume: Some(Resume {
                line: "claude --resume 1".into(),
                submit: true,
                cwd: "/tmp/a".into(),
                program_name: Some("agent-wrap".into()),
            }),
        };
        workspace.add_tab(
            Some(pane),
            session.clone(),
            Some(restore),
            TabState::Waiting,
        );
        assert!(workspace.close_tab(pane, initial));
        workspace.window = Some(WindowFrame {
            display: "display".into(),
            x: 10.0,
            y: 20.0,
            width: 800.0,
            height: 600.0,
            fullscreen: true,
        });
        let tab = workspace.focused_tab().unwrap().id();
        assert!(workspace.rename_tab(tab, "코드 검토"));
        stored::save(&path, &workspace).unwrap();
        let Loaded::Saved(restored) = load(&path).unwrap() else {
            panic!("expected restored")
        };
        assert_eq!(restored.focused_tab().unwrap().state, TabState::Live);
        assert_eq!(
            restored.focused_tab().unwrap().name.as_deref(),
            Some("코드 검토")
        );
        workspace.begin_waiting_tabs(pane, |_, _| {});
        assert_eq!(
            workspace.complete_tab_creation(&session, Ok(())),
            Some(pane)
        );
        assert_eq!(restored, workspace);
        fs::remove_dir_all(&dir).unwrap();
    }
}
