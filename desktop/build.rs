fn main() {
    // The app's own commands, declared so a capability can grant them (page_cursor.rs): the
    // window's page is the node's, on a loopback origin Tauri counts as remote, and a remote page
    // reaches a command only through an explicit grant. `page_cursor` is the only one.
    tauri_build::try_build(
        tauri_build::Attributes::new()
            .app_manifest(tauri_build::AppManifest::new().commands(&["page_cursor"])),
    )
    .expect("tauri-build");
}
