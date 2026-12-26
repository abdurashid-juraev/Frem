const WINDOWS_APP_MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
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
</assembly>"#;

fn main() {
    println!("cargo:rerun-if-changed=ui/overlay.slint");
    println!("cargo:rerun-if-changed=assets/");

    slint_build::compile("ui/overlay.slint").unwrap();

    // Use CARGO_CFG_TARGET_OS because build scripts compile for the HOST,
    // whereas resource embedding must track the TARGET OS (including Linux -> Windows cross-builds).
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();

    if target_os == "windows" {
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
    res.set_manifest(WINDOWS_APP_MANIFEST);
    res.compile().unwrap();
}

/// Embeds `assets/icon.ico` and the `PerMonitorV2` DPI-awareness manifest when cross-compiling
/// Windows binaries from a non-Windows (e.g. Linux MinGW) host via `x86_64-w64-mingw32-windres`.
#[cfg(not(target_os = "windows"))]
fn windows_resources() {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    let Ok(out_dir_str) = std::env::var("OUT_DIR") else {
        return;
    };
    let Ok(manifest_dir_str) = std::env::var("CARGO_MANIFEST_DIR") else {
        return;
    };
    let out_dir = PathBuf::from(out_dir_str);
    let icon_path = Path::new(&manifest_dir_str).join("assets").join("icon.ico");
    let manifest_path = out_dir.join("frem.manifest");
    let rc_path = out_dir.join("frem_res.rc");
    let obj_path = out_dir.join("frem_res.o");

    if std::fs::write(&manifest_path, WINDOWS_APP_MANIFEST).is_err() {
        println!("cargo:warning=Failed to write Windows manifest in OUT_DIR");
        return;
    }

    let escape_rc_path = |p: &Path| p.to_string_lossy().replace('\\', "\\\\");
    let mut rc_contents = String::new();
    if icon_path.is_file() {
        rc_contents.push_str(&format!("1 ICON \"{}\"\n", escape_rc_path(&icon_path)));
    }
    // 24 == RT_MANIFEST, 1 == CREATEPROCESS_MANIFEST_RESOURCE_ID
    rc_contents.push_str(&format!("1 24 \"{}\"\n", escape_rc_path(&manifest_path)));

    if std::fs::write(&rc_path, rc_contents).is_err() {
        println!("cargo:warning=Failed to write Windows .rc script in OUT_DIR");
        return;
    }

    let windres_candidates = [
        std::env::var("WINDRES").ok(),
        Some("x86_64-w64-mingw32-windres".to_string()),
        Some("windres".to_string()),
    ];

    let mut compiled = false;
    for candidate in windres_candidates.into_iter().flatten() {
        let status = Command::new(&candidate)
            .args([
                "--input",
                &rc_path.to_string_lossy(),
                "--output",
                &obj_path.to_string_lossy(),
                "--output-format=coff",
            ])
            .status();
        if let Ok(st) = status {
            if st.success() && obj_path.is_file() {
                println!("cargo:rustc-link-arg-bins={}", obj_path.display());
                compiled = true;
                break;
            }
        }
    }

    if !compiled {
        println!(
            "cargo:warning=x86_64-w64-mingw32-windres not found; cross-compiled Windows binary will lack embedded icon/DPI manifest"
        );
    }
}
