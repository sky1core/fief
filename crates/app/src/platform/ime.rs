pub(crate) fn discard_marked_text() {
    let mtm = objc2::MainThreadMarker::new().expect("key events run on the main thread");
    if let Some(input_context) = objc2_app_kit::NSTextInputContext::currentInputContext(mtm) {
        input_context.discardMarkedText();
    }
}
