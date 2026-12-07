#[cfg(target_os = "macos")]
mod appearance;
#[cfg(target_os = "macos")]
mod fonts;
#[cfg(target_os = "macos")]
mod ime;
mod instance;
mod notifications;
#[cfg(target_os = "macos")]
mod power;
#[cfg(target_os = "macos")]
mod spinner_layers;

pub(super) use notifications::NotificationResponse;

pub(super) fn spinner_layers(
    _window: &Window,
) -> Option<Box<dyn crate::working_spinner::SpinnerLayers>> {
    #[cfg(target_os = "macos")]
    {
        spinner_layers::MacSpinnerLayers::new(_window)
            .map(|layers| Box::new(layers) as Box<dyn crate::working_spinner::SpinnerLayers>)
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

use fief_core::{protocol::SessionId, theme::Appearance};
use fief_model::screen::{PathCandidate, PathCandidates};
use gpui::{App, Global, Window};
#[cfg(target_os = "macos")]
use objc2::{
    msg_send,
    rc::Retained,
    runtime::{AnyObject, Bool},
};
#[cfg(target_os = "macos")]
use objc2_app_kit::NSWorkspace;
#[cfg(target_os = "macos")]
use objc2_foundation::{NSNumber, NSString, NSURL, NSURLResourceKey};
use std::{
    fs::{File, Metadata},
    io,
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

#[cfg(target_os = "macos")]
pub(super) type PathOpener = Box<dyn FnOnce(PathBuf, std::fs::Metadata) + Send>;

pub(super) trait Platform {
    #[cfg(target_os = "macos")]
    fn apply_appearance(&self, appearance: Option<Appearance>);
    fn system_appearance(&self, cx: &App) -> Appearance;
    fn start_window_move(&self, window: &Window);
    fn titlebar_double_click(&self, window: &Window);

    #[cfg(target_os = "macos")]
    fn fixed_pitch_families(&self) -> Vec<String>;
    #[cfg(target_os = "macos")]
    fn discard_marked_text(&self);
    #[cfg(target_os = "macos")]
    fn path_opener(&self) -> PathOpener;

    fn notification_post_delay(&self) -> Option<Duration>;
    fn post_notification(&self, session: &SessionId, title: &str, body: &str);
    fn post_app_notification(
        &self,
        title: &str,
        body: &str,
        response: Option<NotificationResponse>,
    );
    fn withdraw_notification(&self, session: &SessionId);
    fn withdraw_all_notifications(&self);
    fn set_badge_count(&self, count: usize);
    fn set_keep_awake(&self, active: bool);
}

pub(super) struct AppPlatform(pub(super) Rc<dyn Platform>);

impl Global for AppPlatform {}

pub(super) fn get(cx: &App) -> &dyn Platform {
    cx.global::<AppPlatform>().0.as_ref()
}

pub(super) fn resolve_link_path(
    candidates: &PathCandidates,
    cwd: Option<&Path>,
    home: &Path,
    is_current: impl Fn() -> bool,
) -> Option<(PathCandidate, Metadata)> {
    candidates.resolve(cwd, home, Path::symlink_metadata, is_current)
}

#[cfg(target_os = "macos")]
pub(super) fn open_link_path(candidates: PathCandidates, cwd: Option<PathBuf>, cx: &App) {
    let home = crate::widgets::home_dir(cx).to_owned();
    let open = get(cx).path_opener();
    cx.background_executor()
        .spawn(async move {
            if let Some((candidate, metadata)) =
                resolve_link_path(&candidates, cwd.as_deref(), &home, || true)
            {
                open(candidate.path, metadata);
            }
        })
        .detach();
}

pub(super) fn open_resolved_path(path: PathBuf, _cx: &App) {
    #[cfg(target_os = "macos")]
    {
        let open = get(_cx).path_opener();
        _cx.background_executor()
            .spawn(async move {
                if let Ok(metadata) = path.symlink_metadata() {
                    open(path, metadata);
                }
            })
            .detach();
    }
    #[cfg(not(target_os = "macos"))]
    drop(path);
}

pub(super) fn reveal_path(path: PathBuf, _cx: &App) {
    #[cfg(target_os = "macos")]
    _cx.background_executor()
        .spawn(async move {
            objc2::rc::autoreleasepool(|_| {
                if let Some(url) = NSURL::from_file_path(&path) {
                    NSWorkspace::sharedWorkspace().activateFileViewerSelectingURLs(
                        &objc2_foundation::NSArray::from_slice(&[url.as_ref()]),
                    );
                }
            });
        })
        .detach();
    #[cfg(not(target_os = "macos"))]
    drop(path);
}

#[cfg(target_os = "macos")]
fn resource_value(url: &NSURL, key: &NSURLResourceKey) -> Option<Retained<AnyObject>> {
    let mut value = None;
    unsafe { url.getResourceValue_forKey_error(&mut value, key) }.ok()?;
    value
}

#[cfg(target_os = "macos")]
pub(super) struct VolumeSpace {
    pub bytes: u64,
    pub text: String,
    pub volume: Option<(PathBuf, String)>,
}

#[cfg(target_os = "macos")]
pub(super) fn volume_available_space(folder: &Path) -> Option<VolumeSpace> {
    use objc2_foundation::{
        NSArray, NSByteCountFormatter, NSByteCountFormatterCountStyle,
        NSURLVolumeAvailableCapacityForImportantUsageKey, NSURLVolumeLocalizedNameKey,
        NSURLVolumeURLKey,
    };

    if !folder.is_absolute() {
        return None;
    }
    let folder = folder.canonicalize().ok()?;
    objc2::rc::autoreleasepool(|_| {
        let url = NSURL::from_directory_path(&folder)?;
        let (capacity_key, volume_key, name_key) = unsafe {
            (
                NSURLVolumeAvailableCapacityForImportantUsageKey,
                NSURLVolumeURLKey,
                NSURLVolumeLocalizedNameKey,
            )
        };
        let values = url
            .resourceValuesForKeys_error(&NSArray::from_slice(&[
                capacity_key,
                volume_key,
                name_key,
            ]))
            .ok()?;
        let capacity = values
            .objectForKey(capacity_key)?
            .downcast::<NSNumber>()
            .ok()?;
        let capacity = capacity.longLongValue();
        let bytes = u64::try_from(capacity).ok()?;
        let formatted = NSByteCountFormatter::stringFromByteCount_countStyle(
            capacity,
            NSByteCountFormatterCountStyle::File,
        );
        let volume = (|| {
            let path = values
                .objectForKey(volume_key)?
                .downcast::<NSURL>()
                .ok()?
                .to_file_path()?;
            let name = values
                .objectForKey(name_key)?
                .downcast::<NSString>()
                .ok()?
                .to_string();
            Some((path, name))
        })();
        Some(VolumeSpace {
            bytes,
            text: format!("{formatted} free"),
            volume,
        })
    })
}

#[cfg(target_os = "macos")]
fn resource_flag(url: &NSURL, key: &NSURLResourceKey) -> Option<bool> {
    Some(
        resource_value(url, key)?
            .downcast::<NSNumber>()
            .ok()?
            .boolValue(),
    )
}

#[cfg(target_os = "macos")]
fn resolve_file_target(clicked: &Path) -> Option<PathBuf> {
    use objc2_foundation::{
        NSURLBookmarkResolutionOptions, NSURLIsAliasFileKey, NSURLIsSymbolicLinkKey,
    };
    use std::collections::HashSet;

    let mut path = clicked.to_owned();
    let mut visited = HashSet::new();
    loop {
        if !visited.insert(path.clone()) {
            return None;
        }
        let url = NSURL::from_file_path(&path)?;
        let symbolic_link = resource_flag(&url, unsafe { NSURLIsSymbolicLinkKey })?;
        let canonical = path.canonicalize().ok()?;
        if symbolic_link || canonical != path {
            path = canonical;
        } else if resource_flag(&url, unsafe { NSURLIsAliasFileKey })? {
            let target = NSURL::URLByResolvingAliasFileAtURL_options_error(
                &url,
                NSURLBookmarkResolutionOptions::WithoutUI
                    | NSURLBookmarkResolutionOptions::WithoutMounting,
            )
            .ok()?;
            if !target.isFileURL()
                || target.host().is_some_and(|host| {
                    let host = host.to_string();
                    !host.is_empty() && !host.eq_ignore_ascii_case("localhost")
                })
            {
                return None;
            }
            path = target.to_file_path()?;
        } else {
            return Some(path);
        }
    }
}

#[cfg(target_os = "macos")]
enum FileAction {
    Reveal,
    Directory(Retained<NSString>),
    Open(Retained<NSURL>),
}

#[cfg(target_os = "macos")]
fn file_action(clicked: &Path) -> FileAction {
    use objc2_foundation::{NSURLContentTypeKey, NSURLIsPackageKey};
    use std::os::unix::fs::PermissionsExt;

    let Some(target) = resolve_file_target(clicked) else {
        return FileAction::Reveal;
    };
    let Ok(metadata) = target.metadata() else {
        return FileAction::Reveal;
    };
    let Some(url) = NSURL::from_path(&target, metadata.is_dir(), None) else {
        return FileAction::Reveal;
    };
    if resource_flag(&url, unsafe { NSURLIsPackageKey }) != Some(false) {
        return FileAction::Reveal;
    }
    if metadata.is_dir() {
        if let Some(path) = target.to_str() {
            return FileAction::Directory(NSString::from_str(path));
        }
    } else if metadata.is_file()
        && metadata.permissions().mode() & 0o111 == 0
        && let Some(content_type) = resource_value(&url, unsafe { NSURLContentTypeKey })
        && is_openable_document_type(&content_type)
    {
        return FileAction::Open(url);
    }
    FileAction::Reveal
}

#[cfg(target_os = "macos")]
fn is_openable_document_type(content_type: &AnyObject) -> bool {
    #[link(name = "UniformTypeIdentifiers", kind = "framework")]
    unsafe extern "C" {
        static UTTypeText: &'static AnyObject;
        static UTTypeImage: &'static AnyObject;
        static UTTypePDF: &'static AnyObject;
        static UTTypeAudiovisualContent: &'static AnyObject;
        static UTTypeScript: &'static AnyObject;
        static UTTypeExecutable: &'static AnyObject;
        static UTTypeInternetLocation: &'static AnyObject;
        static UTTypeInternetShortcut: &'static AnyObject;
    }

    let conforms = |kind: &AnyObject| {
        let result: Bool = unsafe { msg_send![content_type, conformsToType: kind] };
        result.as_bool()
    };
    let dynamic: Bool = unsafe { msg_send![content_type, isDynamic] };
    unsafe {
        !dynamic.as_bool()
            && [UTTypeText, UTTypeImage, UTTypePDF, UTTypeAudiovisualContent]
                .into_iter()
                .any(conforms)
            && ![
                UTTypeScript,
                UTTypeExecutable,
                UTTypeInternetLocation,
                UTTypeInternetShortcut,
            ]
            .into_iter()
            .any(conforms)
    }
}

pub(super) struct NativePlatform {
    _instance_lock: File,
    notifications: notifications::Notifications,
    #[cfg(target_os = "macos")]
    sleep_assertion: power::IdleSleepAssertion,
}

impl NativePlatform {
    pub(super) fn new(
        state_dir: &Path,
        responses: async_channel::Sender<NotificationResponse>,
    ) -> io::Result<Self> {
        let instance_lock = instance::acquire_instance_lock(state_dir)?;
        Ok(Self {
            _instance_lock: instance_lock,
            notifications: notifications::Notifications::new(responses),
            #[cfg(target_os = "macos")]
            sleep_assertion: power::IdleSleepAssertion::default(),
        })
    }
}

impl Platform for NativePlatform {
    fn start_window_move(&self, window: &Window) {
        window.start_window_move();
    }

    fn titlebar_double_click(&self, window: &Window) {
        window.titlebar_double_click();
    }

    #[cfg(target_os = "macos")]
    fn apply_appearance(&self, value: Option<Appearance>) {
        appearance::apply(value);
    }

    fn system_appearance(&self, _cx: &App) -> Appearance {
        #[cfg(target_os = "macos")]
        {
            appearance::system_appearance()
        }
        #[cfg(not(target_os = "macos"))]
        {
            use gpui::WindowAppearance;
            match _cx.window_appearance() {
                WindowAppearance::Light | WindowAppearance::VibrantLight => Appearance::Light,
                WindowAppearance::Dark | WindowAppearance::VibrantDark => Appearance::Dark,
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn fixed_pitch_families(&self) -> Vec<String> {
        fonts::fixed_pitch_families()
    }

    #[cfg(target_os = "macos")]
    fn discard_marked_text(&self) {
        ime::discard_marked_text();
    }

    #[cfg(target_os = "macos")]
    fn path_opener(&self) -> PathOpener {
        use objc2_foundation::NSArray;

        Box::new(|clicked, metadata| {
            objc2::rc::autoreleasepool(|_| {
                let workspace = NSWorkspace::sharedWorkspace();
                match file_action(&clicked) {
                    FileAction::Reveal => {
                        if let Some(url) = NSURL::from_path(&clicked, metadata.is_dir(), None) {
                            workspace.activateFileViewerSelectingURLs(&NSArray::from_slice(&[
                                url.as_ref()
                            ]));
                        }
                    }
                    FileAction::Directory(path) => {
                        workspace.selectFile_inFileViewerRootedAtPath(None, &path);
                    }
                    FileAction::Open(url) => {
                        workspace.openURL(&url);
                    }
                }
            });
        })
    }

    fn notification_post_delay(&self) -> Option<Duration> {
        self.notifications.post_delay()
    }

    fn post_notification(&self, session: &SessionId, title: &str, body: &str) {
        self.notifications.post(session, title, body);
    }

    fn post_app_notification(
        &self,
        title: &str,
        body: &str,
        response: Option<NotificationResponse>,
    ) {
        self.notifications.post_app(title, body, response);
    }

    fn withdraw_notification(&self, session: &SessionId) {
        self.notifications.withdraw(session);
    }

    fn withdraw_all_notifications(&self) {
        self.notifications.withdraw_all();
    }

    fn set_badge_count(&self, count: usize) {
        self.notifications.set_badge_count(count);
    }

    fn set_keep_awake(&self, _active: bool) {
        #[cfg(target_os = "macos")]
        if let Err(code) = self.sleep_assertion.set_active(_active) {
            eprintln!("Fief: could not set idle sleep prevention to {_active}: {code:#x}");
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn volume_space_includes_the_identity_and_display_name() {
        let folder = std::env::temp_dir();
        let space = volume_available_space(&folder).expect("local volume capacity");
        let (volume, name) = space.volume.expect("local volume identity and name");
        assert!(volume.is_absolute());
        assert!(!name.is_empty());
        assert!(space.text.ends_with(" free"));
    }

    #[test]
    fn allowed_document_types_are_opened() {
        use std::fs;

        let dir = std::env::temp_dir().join(format!("fief-file-links-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        for name in ["report.txt", "image.png", "document.pdf", "video.mp4"] {
            let file = dir.join(name);
            fs::write(&file, b"test").unwrap();
            match file_action(&file) {
                FileAction::Open(url) => {
                    assert_eq!(url.to_file_path().unwrap(), file.canonicalize().unwrap());
                }
                _ => panic!("expected {name} to open as a document"),
            }
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_plain_folders_are_opened_and_unsafe_or_unknown_files_are_revealed() {
        use std::{fs, os::unix::fs::PermissionsExt};

        let dir = std::env::temp_dir().join(format!("fief-file-links-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let folder = dir.join("folder");
        fs::create_dir(&folder).unwrap();
        assert!(matches!(file_action(&folder), FileAction::Directory(_)));
        let app = dir.join("Example.app");
        fs::create_dir(&app).unwrap();
        assert!(matches!(file_action(&app), FileAction::Reveal));
        for (name, mode) in [
            ("web.webloc", 0o644),
            ("internet.inetloc", 0o644),
            ("file.fileloc", 0o644),
            ("shortcut.url", 0o644),
            ("run.command", 0o644),
            ("source.sh", 0o644),
            ("script.txt", 0o744),
            ("group.txt", 0o654),
            ("other.txt", 0o645),
            ("unknown.fief-unknown-extension", 0o644),
        ] {
            let file = dir.join(name);
            fs::write(&file, b"#!/bin/sh\n").unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
            assert!(matches!(file_action(&file), FileAction::Reveal), "{name}");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn finder_aliases_and_symlinks_are_classified_by_their_targets() {
        use objc2_foundation::NSURLBookmarkCreationOptions;
        use std::{
            fs,
            os::unix::fs::{PermissionsExt, symlink},
        };

        let dir = std::env::temp_dir().join(format!("fief-file-links-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let folder = dir.join("folder");
        fs::create_dir(&folder).unwrap();
        let launcher = dir.join("report.command");
        fs::write(&launcher, b"test").unwrap();
        let executable = dir.join("executable");
        fs::write(&executable, b"test").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let package = dir.join("Example.app");
        fs::create_dir(&package).unwrap();
        let missing = dir.join("missing");
        fs::write(&missing, b"test").unwrap();
        let broken_symlink = dir.join("broken-symlink");
        symlink(&missing, &broken_symlink).unwrap();
        for (i, target) in [&folder, &launcher, &executable, &package, &missing]
            .into_iter()
            .enumerate()
        {
            let alias = dir.join(format!("alias-{i}"));
            let target_url = NSURL::from_path(target, target.is_dir(), None).unwrap();
            let bookmark = target_url
                .bookmarkDataWithOptions_includingResourceValuesForKeys_relativeToURL_error(
                    NSURLBookmarkCreationOptions::SuitableForBookmarkFile,
                    None,
                    None,
                )
                .unwrap();
            NSURL::writeBookmarkData_toURL_options_error(
                &bookmark,
                &NSURL::from_file_path(&alias).unwrap(),
                0,
            )
            .unwrap();
            let link = dir.join(format!("symlink-{i}"));
            symlink(&alias, &link).unwrap();
            if target == &missing {
                fs::remove_file(&missing).unwrap();
            }
            for clicked in [&alias, &link] {
                assert_eq!(resolve_file_target(clicked), target.canonicalize().ok());
                match file_action(clicked) {
                    FileAction::Directory(path) if target == &folder => {
                        assert_eq!(Path::new(&path.to_string()), target.canonicalize().unwrap());
                    }
                    FileAction::Reveal if target != &folder => {}
                    _ => panic!("unexpected file action for {clicked:?} pointing to {target:?}"),
                }
            }
        }
        assert!(matches!(file_action(&broken_symlink), FileAction::Reveal));
        fs::remove_dir_all(dir).unwrap();
    }
}
