//! On Windows (MSVC), embeds the app's icon (`packaging/icons/model-gateway.ico`) and a
//! VERSIONINFO resource with Cargo.toml's version into the exe, as mdmail's build does. The
//! resource compiler is the SDK's `rc.exe` (PATH, else the newest x64 one under the Windows
//! 10/11 SDK) or LLVM's `llvm-rc` on the PATH. Without one the build still succeeds, without the
//! icon and version, and says so.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=../packaging/icons/model-gateway.ico");
    println!("cargo:rerun-if-changed=../bridge/Cargo.toml");
    println!("cargo:rerun-if-changed=build.rs");
    emit_bridge_version();
    let windows = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows");
    let msvc = std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    if windows && msvc {
        embed();
    }
}

fn emit_bridge_version() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default())
        .join("../bridge/Cargo.toml");
    let version = std::fs::read_to_string(&manifest)
        .ok()
        .and_then(|text| {
            let mut in_pkg = false;
            for line in text.lines() {
                let t = line.trim();
                if t.starts_with('[') {
                    in_pkg = t == "[package]";
                    continue;
                }
                if in_pkg {
                    if let Some(rest) = t.strip_prefix("version") {
                        let rest = rest.trim_start();
                        if let Some(rest) = rest.strip_prefix('=') {
                            let val = rest.trim().trim_matches('"');
                            if !val.is_empty() {
                                return Some(val.to_string());
                            }
                        }
                    }
                }
            }
            None
        })
        .expect("bridge/Cargo.toml must define [package] version");
    println!("cargo:rustc-env=WORKERS_BRIDGE_VERSION={version}");
}

fn embed() {
    let Some((rc, llvm)) = find_rc() else {
        println!("cargo:warning=rc.exe and llvm-rc not found; the exe is built without its icon and version");
        return;
    };
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    let out = PathBuf::from(var("OUT_DIR"));
    let icon = PathBuf::from(var("CARGO_MANIFEST_DIR")).join("../packaging/icons/model-gateway.ico");
    let numeric = format!(
        "{},{},{},0",
        var("CARGO_PKG_VERSION_MAJOR"),
        var("CARGO_PKG_VERSION_MINOR"),
        var("CARGO_PKG_VERSION_PATCH")
    );
    let version = var("CARGO_PKG_VERSION");
    let script = out.join("app.rc");
    let res = out.join("app.res");
    // Numbers only and no #include, so llvm-rc takes the script without a preprocessor.
    let text = format!(
        "1 ICON \"{}\"\n\
         1 VERSIONINFO\nFILEVERSION {numeric}\nPRODUCTVERSION {numeric}\nFILEOS 0x40004\nFILETYPE 0x1\n{{\n\
         BLOCK \"StringFileInfo\" {{ BLOCK \"040904B0\" {{\n\
         VALUE \"CompanyName\", \"Kaan88\"\nVALUE \"FileDescription\", \"Claude Workers\"\n\
         VALUE \"FileVersion\", \"{version}\"\nVALUE \"ProductVersion\", \"{version}\"\n\
         VALUE \"InternalName\", \"model-gateway-desktop\"\nVALUE \"OriginalFilename\", \"model-gateway-desktop.exe\"\n\
         VALUE \"ProductName\", \"Claude Workers\"\n\
         }} }}\nBLOCK \"VarFileInfo\" {{ VALUE \"Translation\", 0x0409, 0x04B0 }}\n}}\n",
        icon.display().to_string().replace('\\', "/")
    );
    if std::fs::write(&script, text).is_err() {
        return;
    }
    let mut command = Command::new(rc);
    if llvm {
        command.arg("/FO").arg(&res).arg("-no-preprocess").arg("--").arg(&script);
    } else {
        command.arg("/nologo").arg("/fo").arg(&res).arg(&script);
    }
    if command.status().map(|s| s.success()).unwrap_or(false) {
        println!("cargo:rustc-link-arg-bins={}", res.display());
    } else {
        println!("cargo:warning=the resource compiler failed; the exe is built without its icon and version");
    }
}

fn find_rc() -> Option<(PathBuf, bool)> {
    let on_path = |name: &str| {
        let paths = std::env::var_os("PATH")?;
        std::env::split_paths(&paths).map(|dir| dir.join(name)).find(|p| p.is_file())
    };
    if let Some(rc) = on_path("rc.exe") {
        return Some((rc, false));
    }
    if let Some(base) = std::env::var_os("ProgramFiles(x86)") {
        let base = PathBuf::from(base).join("Windows Kits/10/bin");
        let mut found: Vec<PathBuf> = std::fs::read_dir(base)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path().join("x64/rc.exe"))
            .filter(|p| p.is_file())
            .collect();
        found.sort();
        if let Some(rc) = found.pop() {
            return Some((rc, false));
        }
    }
    on_path("llvm-rc").map(|rc| (rc, true))
}
