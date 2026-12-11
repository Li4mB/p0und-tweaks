//! Writes the app's icon as an `.ico` file, for tools that need a file (the
//! installer builder): `cargo run -p p0und-icon --example write_ico -- out.ico`.

fn main() {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: write_ico <file.ico>");
        std::process::exit(2);
    };
    if let Err(e) = std::fs::write(&path, p0und_icon::ico(&p0und_icon::ICO_SCALES)) {
        eprintln!("could not write {path}: {e}");
        std::process::exit(1);
    }
}
