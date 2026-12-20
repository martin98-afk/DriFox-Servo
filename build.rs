fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        // GStreamer 1.22 的直接依赖用 @rpath/libgst*.dylib，间接依赖用
        // @rpath/lib/lib*.dylib。优先加载可执行文件旁边随包分发的运行库。
        for root in [
            "@executable_path/lib",
            "@executable_path",
            "/Library/Frameworks/GStreamer.framework/Versions/1.0/lib",
            "/Library/Frameworks/GStreamer.framework/Versions/1.0",
        ] {
            println!("cargo:rustc-link-arg-bin=drifox-servo-host=-Wl,-rpath,{root}");
        }
    }
}
