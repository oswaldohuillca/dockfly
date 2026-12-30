fn main() {
    // include_dir!/rust-embed do not notice new files on their own.
    println!("cargo:rerun-if-changed=migrations");
    println!("cargo:rerun-if-changed=../web/dist");
}
