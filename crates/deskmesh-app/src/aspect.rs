//! Keeping a Watch window's shape while the user resizes it.

// STUB aspect: replaced by the watch-aspect branch
/// Makes the system keep `window` in the shape of a `width` by `height`
/// picture, plus a bar of `bar` logical pixels above it (0 in full screen),
/// while the user resizes it.
pub fn lock_aspect(window: &slint::Window, width: u32, height: u32, bar: f32) {
    let _ = (window, width, height, bar);
}
