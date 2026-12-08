fn main() {
    println!("cargo:rerun-if-env-changed=AVALON_LOCAL_TESTS");
    println!("cargo:rustc-check-cfg=cfg(avalon_local_tests)");
    if std::env::var("AVALON_LOCAL_TESTS").as_deref() == Ok("1") {
        assert!(
            std::path::Path::new("src/test_file/mod.rs").is_file(),
            "AVALON_LOCAL_TESTS=1 需要本地自测入口 src/test_file/mod.rs"
        );
        println!("cargo:rustc-cfg=avalon_local_tests");
    }

    // Windows 清单注入策略：
    //
    // tauri-build 默认会生成一份只含 Common-Controls v6 依赖的清单，并通过
    // `rustc-link-arg-bins` 只塞进可执行文件。lib 的单元测试目标拿不到它，
    // 但同样链接了托盘/窗口符号（comctl32 v6 的 TaskDialogIndirect 等），
    // 启动即报 STATUS_ENTRYPOINT_NOT_FOUND，所有用例都跑不起来。
    //
    // 若再额外用通用 link-arg 注入一份，bin 会出现两个 RT_MANIFEST 资源
    // （CVT1100 资源重复）。因此让 tauri-build 不自带清单，改由下方统一注入
    // 给所有链接目标（bin / cdylib / 测试）。清单内容与 tauri 默认的一致。
    #[cfg(windows)]
    tauri_build::try_build(
        tauri_build::Attributes::new()
            .windows_attributes(tauri_build::WindowsAttributes::new_without_app_manifest()),
    )
    .expect("tauri-build 失败");

    #[cfg(not(windows))]
    tauri_build::build();

    #[cfg(windows)]
    {
        let root = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR 未设置");
        let manifest = std::path::Path::new(&root).join("app.manifest");
        println!("cargo:rerun-if-changed={}", manifest.display());
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg=/MANIFESTINPUT:{}", manifest.display());
    }
}
