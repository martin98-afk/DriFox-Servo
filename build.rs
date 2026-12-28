// 老版 glibc 的加载器不认识 RELR。只在本机 GNU/Linux 发行构建中按版本启用。
fn supports_relr() -> bool {
    let Ok(output) = std::process::Command::new("getconf")
        .arg("GNU_LIBC_VERSION")
        .output()
    else {
        return false;
    };
    let version = String::from_utf8_lossy(&output.stdout);
    output.status.success()
        && version
            .trim()
            .strip_prefix("glibc 2.")
            .and_then(|minor| minor.parse::<u32>().ok())
            .is_some_and(|minor| minor >= 36)
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("PROFILE").as_deref() == Ok("release")
        && std::env::var("TARGET").as_deref() == Ok("x86_64-unknown-linux-gnu")
        && std::env::var("HOST") == std::env::var("TARGET")
        && supports_relr()
    {
        println!("cargo:rustc-link-arg-bin=drifox-servo-host=-Wl,-z,pack-relative-relocs");
    }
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
