fn main() {
    // Rerun when UI or assets change (item 6)
    println!("cargo:rerun-if-changed=ui/overlay.slint");
    println!("cargo:rerun-if-changed=assets/");

    slint_build::compile("ui/overlay.slint").unwrap();

    // Item 6: use std::env::var("CARGO_CFG_TARGET_OS") – build scripts run on the host,
    // so #[cfg(target_os = "...")] tests the HOST, not the cross-compilation target.
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();

    if target_os == "windows" {
        // winres is a [target.'cfg(windows)'.build-dependencies] entry, so this branch
        // is only reachable when cross-compiling or building natively on Windows.
        // On Linux hosts this branch is never taken.
        windows_resources();
    }

    if target_os == "linux" {
        if let Ok(home) = std::env::var("HOME") {
            let local_lib = std::path::Path::new(&home).join(".local").join("lib");
            if local_lib.is_dir() {
                println!("cargo:rustc-link-search=native={}", local_lib.display());
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn windows_resources() {
    let mut res = winres::WindowsResource::new();
    res.set_icon("assets/icon.ico");
    res.set_manifest(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0" xmlns:asmv3="urn:schemas-microsoft-com:asm.v3">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity
        type="win32"
        name="Microsoft.Windows.Common-Controls"
        version="6.0.0.0"
        processorArchitecture="*"
        publicKeyToken="6595b64144ccf1df"
        language="*"
      />
    </dependentAssembly>
  </dependency>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <asmv3:application>
    <asmv3:windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </asmv3:windowsSettings>
  </asmv3:application>
</assembly>"#,
    );
    res.compile().unwrap();
}

#[cfg(not(target_os = "windows"))]
fn windows_resources() {}
