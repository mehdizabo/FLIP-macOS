fn main() {
    cc::Build::new()
        .file("third_party/ufbx/ufbx.c")
        .file("third_party/ufbx_shim.c")
        .include("third_party/ufbx")
        .flag_if_supported("-w")
        .opt_level(2)
        .compile("ufbx");
    println!("cargo:rerun-if-changed=third_party/ufbx/ufbx.c");
    println!("cargo:rerun-if-changed=third_party/ufbx/ufbx.h");
    println!("cargo:rerun-if-changed=third_party/ufbx_shim.c");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rerun-if-changed=../native-bridge/bin/flip-macos-bridge");
        if let Ok(out_dir) = std::env::var("OUT_DIR") {
            let mut p = std::path::PathBuf::from(out_dir);
            // target/<profile>/build/<crate-hash>/out -> target/<profile>
            for _ in 0..3 {
                if !p.pop() {
                    break;
                }
            }
            let stale_bridge = p.join("flip-macos-bridge");
            if stale_bridge.exists() {
                let _ = std::fs::remove_file(&stale_bridge);
            }
        }
    }
    tauri_build::build()
}
