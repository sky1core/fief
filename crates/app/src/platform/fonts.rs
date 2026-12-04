pub(crate) fn fixed_pitch_families() -> Vec<String> {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSFont, NSFontManager, NSFontTraitMask};

    let mtm = MainThreadMarker::new().expect("settings run on the main thread");
    let manager = NSFontManager::sharedFontManager(mtm);
    let Some(names) = manager.availableFontNamesWithTraits(NSFontTraitMask::FixedPitchFontMask)
    else {
        return Vec::new();
    };
    let mut families: Vec<_> = names
        .iter()
        .filter_map(|name| NSFont::fontWithName_size(&name, 12.0)?.familyName())
        .map(|family| family.to_string())
        .collect();
    families.sort_by_cached_key(|family| (family.to_lowercase(), family.clone()));
    families.dedup();
    families
}
