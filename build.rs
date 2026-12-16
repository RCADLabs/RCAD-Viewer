fn main() {
    println!("cargo:rerun-if-changed=rcad.rc");
    println!("cargo:rerun-if-changed=assets/rcad.ico");
    embed_resource::compile("rcad.rc", embed_resource::NONE)
        .manifest_optional()
        .unwrap();
}
