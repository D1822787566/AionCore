fn main() {
    // include_dir embeds this sibling tree but does not track changes on stable Rust.
    println!("cargo:rerun-if-changed=../aionui-app/assets/builtin-skills");
}
