//! Compiles D3D12 Memory Allocator and the layer's two C functions over it (`d3d12ma/`), for
//! `src/texheap.rs`. Only a Windows target has D3D12.

fn main() {
    println!("cargo:rerun-if-changed=d3d12ma");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut build = cc::Build::new();
    build
        .cpp(true)
        .std("c++17")
        // Avoid MSVC 17.10+ constexpr std::mutex ABI break (0xc0000005 in MSVCP140.dll!_Mtx_lock
        // on machines with Visual C++ Redistributable < 14.40).
        .define("_DISABLE_CONSTEXPR_MUTEX_CONSTRUCTOR", None)
        .include("d3d12ma")
        .file("d3d12ma/D3D12MemAlloc.cpp")
        .file("d3d12ma/shim.cpp")
        .warnings(false);
    // The shim catches what its counts throw (`d3d12ma/shim.cpp`); without
    // `/EHsc` MSVC catches it but runs no destructor on the way, so a lock
    // taken by a guard stays taken. GCC and Clang unwind by default.
    // (LarpCity PR #5691.)
    if build.get_compiler().is_like_msvc() {
        build.flag("/EHsc");
    }
    build.compile("larp_d3d12ma");
    // Keep MSVC's SEH in plain C, separate from the C++ shim's /EHsc.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
        && std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("x86_64")
    {
        cc::Build::new().file("d3d12ma/seh_guard.c").compile("larp_seh_guard");
    }
    // MinGW needs libuuid.a for D3D12MA's IID_IUnknown (PR #356).
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("gnu") {
        println!("cargo:rustc-link-lib=uuid");
    }
    compile_fsrfg_mfg_shaders();
}

fn compile_fsrfg_mfg_shaders() {
    let shader = "shaders/fsrfg_pass190_mfg.hlsl";
    println!("cargo:rerun-if-changed={shader}");
    println!("cargo:rerun-if-env-changed=DXC");
    let dxc = std::env::var("DXC").unwrap_or_else(|_| "dxc".to_owned());
    let out_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let variants = [
        ("pass190_4k_1_3.dxil", "11544u", "0.33333334f"),
        ("pass190_4k_2_3.dxil", "11544u", "0.66666669f"),
        ("pass190_4k_1_4.dxil", "11544u", "0.25f"),
        ("pass190_4k_3_4.dxil", "11544u", "0.75f"),
        ("pass190_8k_1_3.dxil", "23064u", "0.33333334f"),
        ("pass190_8k_2_3.dxil", "23064u", "0.66666669f"),
        ("pass190_8k_1_4.dxil", "23064u", "0.25f"),
        ("pass190_8k_3_4.dxil", "23064u", "0.75f"),
    ];
    for (name, stride, t) in variants {
        let out = out_dir.join(name);
        let status = std::process::Command::new(&dxc)
            .args([
                "-T", "cs_6_6",
                "-E", "main",
                "-enable-16bit-types",
                &format!("-DMFG_STRIDE={stride}"),
                &format!("-DMFG_T={t}"),
                "-DMFG_LEAN=2.0f",
                shader,
                "-Fo",
            ])
            .arg(&out)
            .status()
            .unwrap_or_else(|e| panic!("failed to run DXC ({dxc}) for {name}: {e}"));
        assert!(status.success(), "DXC failed compiling {name} (exit {status})");
    }
}
