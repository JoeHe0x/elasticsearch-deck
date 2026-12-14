//! Embeds the application icon into the Windows executable.

#![allow(
    clippy::unwrap_used,
    reason = "a failed build script should abort the build"
)]

fn main() {
    #[cfg(windows)]
    embed_resource::compile("assets/icon.rc", embed_resource::NONE)
        .manifest_optional()
        .unwrap();
}
