fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let source = "src/agent_cleanup/darwin_pid.c";
        println!("cargo:rerun-if-changed={source}");
        cc::Build::new().file(source).compile("cublet_darwin_pid");
    }
}
