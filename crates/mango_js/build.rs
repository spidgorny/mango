fn main() {
    #[cfg(all(feature = "quickjs", not(feature = "v8")))]
    {
        let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
        let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
        if target_arch == "arm" && target_os == "linux" {
            println!("cargo:rerun-if-env-changed=MANGO_NO_LIBATOMIC");
            // QuickJS uses 64-bit C11 atomics (__atomic_*_8), which GCC on 32-bit ARMv6
            // lowers to libatomic helper calls. Zig links compiler_rt statically instead.
            if std::env::var("MANGO_NO_LIBATOMIC").as_deref() != Ok("1") {
                println!("cargo:rustc-link-lib=atomic");
            }
        }
    }
}
