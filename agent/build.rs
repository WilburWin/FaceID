fn main() {
    for asset in ["app.rc", "app.manifest", "faceid.ico"] {
        println!("cargo:rerun-if-changed={asset}");
    }
    embed_resource::compile("app.rc", embed_resource::NONE)
        .manifest_required()
        .unwrap();
}
