use std::path::{Path, PathBuf};
use std::{env, fs};

fn main() {
    // NOTE: The schemas are shared with the C++ worker until this crate replaces it.
    let fbs_dir = Path::new("../worker/fbs");
    let mut fbs_files = Vec::new();

    collect_fbs_files(fbs_dir, &mut fbs_files);
    // The order in which a directory is listed depends on the filesystem.
    fbs_files.sort();

    println!("cargo:rerun-if-changed={}", fbs_dir.display());

    let declarations = planus_translation::translate_files(&fbs_files)
        .expect("Failed to translate flatbuffers files");
    let out_dir = env::var("OUT_DIR").expect("OUT_DIR is not set");

    fs::write(
        Path::new(&out_dir).join("fbs.rs"),
        planus_codegen::generate_rust(&declarations, false)
            .expect("Failed to generate Rust code from flatbuffers"),
    )
    .expect("Failed to write generated Rust flatbuffers into fbs.rs");
}

/// Collects the flatbuffers schemas in `dir` and its subdirectories.
fn collect_fbs_files(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("Failed to read flatbuffers directory") {
        let path = entry
            .expect("Failed to read flatbuffers directory entry")
            .path();

        if path.is_dir() {
            collect_fbs_files(&path, files);
        } else if path.extension() == Some("fbs".as_ref()) {
            files.push(path);
        }
    }
}
