//! The panel is built separately (`panel/`, `npm run build`). Create an empty
//! output folder so the server also compiles without it.

fn main() {
    let dist = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../panel/dist");
    if let Err(err) = std::fs::create_dir_all(&dist) {
        println!("cargo::warning=could not create {}: {err}", dist.display());
    }
    println!("cargo::rerun-if-changed=../panel/dist");
}
