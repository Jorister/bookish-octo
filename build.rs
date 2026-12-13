fn main() {
    println!("cargo:rerun-if-changed=assets/vidyaclips-icon.ico");

    // Embed the icon as a native Windows executable resource. This makes the
    // icon visible in Explorer, shortcuts, and the taskbar without requiring
    // the ICO file to sit beside the built executable.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut resources = winres::WindowsResource::new();
        resources.set_icon("assets/vidyaclips-icon.ico");
        resources
            .compile()
            .expect("failed to embed the VidyaClips Windows icon");
    }
}
