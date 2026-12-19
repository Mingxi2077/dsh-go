fn main() {
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        println!("cargo:rerun-if-changed=host.rc");
        println!("cargo:rerun-if-changed=../../assets/icons/app_icon.ico");
        embed_resource::compile_for("host.rc", ["dsh-agent-host"], embed_resource::NONE)
            .manifest_required()
            .expect("Windows host resources");
    }
}
