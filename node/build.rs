// The app's own pictures (Curtis, 2026-09-29): every file under the repository's
// `default_media/` is compiled into the node, file after file, and every persona sees them in
// their files, tagged by the folders they sit in. Add a file and rebuild: everyone has it.
// Remove one and rebuild: it's gone. `src/builtin.rs` reads the table this writes.
//
// And the store a build is for (plans/STORES.md, section 3): `RINGTOME_STORE=play` or
// `RINGTOME_STORE=app-store` at build time, checked here so a misspelling fails the build instead
// of shipping a store build that behaves like a download. `src/store.rs` reads it.

use std::path::{Path, PathBuf};

fn main() {
    store_build();
    let manifest =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"));
    ui_built(&manifest);
    let root = manifest.join("../default_media");
    // A directory here is scanned whole by cargo: an added, removed or changed file reruns this.
    println!("cargo:rerun-if-changed={}", root.display());

    let mut files: Vec<(String, PathBuf)> = Vec::new();
    if root.is_dir() {
        walk(&root, &root, &mut files);
    }
    files.sort();

    let mut out = String::from("pub static FILES: &[(&str, &[u8])] = &[\n");
    for (rel, abs) in &files {
        out.push_str(&format!("    ({rel:?}, include_bytes!({:?})),\n", abs.display().to_string()));
    }
    out.push_str("];\n");
    let dest = PathBuf::from(std::env::var("OUT_DIR").expect("cargo sets OUT_DIR"))
        .join("default_media.rs");
    std::fs::write(dest, out).expect("writing the default media table");
}

/// The UI the node bakes in (src/ui.rs `include_str!`s the bundles, `include_bytes!`s the AV1
/// player) is built by npm and `just`, not cargo, so a fresh clone has none of it. Said here, in
/// words, rather than as three "couldn't read file" errors from deep in ui.rs (2026-12-17,
/// POLISH_AUDIT item 20). Watched, so a build after they're made, or after they're gone, asks again.
fn ui_built(manifest: &Path) {
    let missing: Vec<&str> =
        ["js/target/js/bundle.js", "js/target/css/bundle.css", "js/target/wasm/av1play.wasm"]
            .into_iter()
            .filter(|f| {
                let path = manifest.join(f);
                println!("cargo:rerun-if-changed={}", path.display());
                !path.is_file()
            })
            .collect();
    if !missing.is_empty() {
        panic!(
            "the node bakes in its UI, which isn't built yet ({}). Run `just ui-ready` in node/ \
             (or `just install`, which runs it), then build again.",
            missing.join(", ")
        );
    }
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue; // .DS_Store and friends
        }
        if path.is_dir() {
            walk(root, &path, out);
            continue;
        }
        // Pictures only, and only the one kind every browser draws unaided: a PNG (a still, or an
        // animated APNG) is served to the page exactly as it sits in the folder.
        if !name.to_ascii_lowercase().ends_with(".png") {
            println!("cargo:warning=default_media: {} is not a PNG - left out", path.display());
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .expect("walked from the root")
            .to_string_lossy()
            .replace('\\', "/");
        let abs = path.canonicalize().unwrap_or(path);
        out.push((rel, abs));
    }
}

/// The stores a build can be for. Anything else set is a mistake worth stopping for.
const STORES: &[&str] = &["play", "app-store"];

fn store_build() {
    println!("cargo:rerun-if-env-changed=RINGTOME_STORE");
    let store = std::env::var("RINGTOME_STORE").unwrap_or_default();
    let store = store.trim();
    if store.is_empty() {
        return;
    }
    assert!(
        STORES.contains(&store),
        "RINGTOME_STORE={store:?}: a store build is for one of {STORES:?}, or unset for a download"
    );
    println!("cargo:rustc-env=RINGTOME_STORE_BUILD={store}");
}
