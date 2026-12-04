use fief_core::theme::Appearance;

pub(crate) fn apply(appearance: Option<Appearance>) {
    use objc2_app_kit::{NSAppearance, NSAppearanceNameAqua, NSAppearanceNameDarkAqua};

    let name = match appearance {
        None => None,
        Some(Appearance::Light) => Some(unsafe { NSAppearanceNameAqua }),
        Some(Appearance::Dark) => Some(unsafe { NSAppearanceNameDarkAqua }),
    };
    let appearance =
        name.map(|name| NSAppearance::appearanceNamed(name).expect("built-in macOS appearance"));
    application().setAppearance(appearance.as_deref());
}

fn application() -> objc2::rc::Retained<objc2_app_kit::NSApplication> {
    let mtm = objc2::MainThreadMarker::new().expect("appearance runs on the main thread");
    objc2_app_kit::NSApplication::sharedApplication(mtm)
}

pub(crate) fn system_appearance() -> Appearance {
    use objc2_app_kit::{NSAppearanceNameAqua, NSAppearanceNameDarkAqua};
    use objc2_foundation::NSArray;

    let (light, dark) = unsafe { (NSAppearanceNameAqua, NSAppearanceNameDarkAqua) };
    let names = NSArray::from_slice(&[light, dark]);
    let matched = application()
        .effectiveAppearance()
        .bestMatchFromAppearancesWithNames(&names)
        .expect("macOS effective appearance matches Aqua or Dark Aqua");
    if &*matched == dark {
        Appearance::Dark
    } else {
        Appearance::Light
    }
}
