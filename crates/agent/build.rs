//! Puts the app's icon, its Windows manifest and its version details into
//! this program. See `p0und-icon` for what they are.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let icon = out.join("p0undui.ico");
    std::fs::write(&icon, p0und_icon::ico(&p0und_icon::ICO_SCALES)).expect("write the icon");
    let mut resources = winresource::WindowsResource::new();
    resources.set_icon(icon.to_str().expect("a UTF-8 build folder"));
    resources.set_manifest(p0und_icon::MANIFEST);
    resources.set("ProductName", p0und_icon::PRODUCT);
    resources.set("CompanyName", p0und_icon::MAKER);
    resources.set("LegalCopyright", p0und_icon::COPYRIGHT);
    resources.set("FileDescription", "p0undUI background agent");
    resources.compile().expect("compile the Windows resources");
}
