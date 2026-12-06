//! Helpers shared by the integration tests.

#![allow(dead_code)]

use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;

/// Builds the test CLAP plugin and returns the path of a `.clap` copy.
pub fn test_clap_bundle() -> PathBuf {
    static P: OnceLock<PathBuf> = OnceLock::new();
    P.get_or_init(|| {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let st = Command::new(cargo).args(["build", "-q", "-p", "ag-test-clap"]).current_dir(&root).status().expect("run cargo");
        assert!(st.success(), "building ag-test-clap failed");
        let target = std::env::var("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(|_| root.join("target"));
        let lib = if cfg!(windows) {
            "ag_test_clap.dll"
        } else if cfg!(target_os = "macos") {
            "libag_test_clap.dylib"
        } else {
            "libag_test_clap.so"
        };
        let src = target.join("debug").join(lib);
        let dir = std::env::temp_dir().join(format!("ag-test-clap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dst = dir.join("ag-test-gain.clap");
        std::fs::copy(&src, &dst).unwrap_or_else(|e| panic!("copy {}: {e}", src.display()));
        dst
    })
    .clone()
}

/// Builds the test VST3 plugin and returns the path of a `.vst3` bundle made
/// from it (`<name>.vst3/Contents/<arch>-<os>/<name>.<ext>`).
pub fn test_vst3_bundle() -> PathBuf {
    static P: OnceLock<PathBuf> = OnceLock::new();
    P.get_or_init(|| {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let st = Command::new(cargo).args(["build", "-q", "-p", "ag-test-vst3"]).current_dir(&root).status().expect("run cargo");
        assert!(st.success(), "building ag-test-vst3 failed");
        let target = std::env::var("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(|_| root.join("target"));
        let (lib, sub, ext) = if cfg!(windows) {
            ("ag_test_vst3.dll", "x86_64-win", "vst3")
        } else if cfg!(target_os = "macos") {
            ("libag_test_vst3.dylib", "MacOS", "")
        } else {
            ("libag_test_vst3.so", &*Box::leak(format!("{}-linux", std::env::consts::ARCH).into_boxed_str()), "so")
        };
        let src = target.join("debug").join(lib);
        let dir = std::env::temp_dir().join(format!("ag-test-vst3-{}", std::process::id()));
        let bundle = dir.join("AG Test Gain.vst3");
        let bin_dir = bundle.join("Contents").join(sub);
        std::fs::create_dir_all(&bin_dir).unwrap();
        let name = if ext.is_empty() { "AG Test Gain".to_string() } else { format!("AG Test Gain.{ext}") };
        std::fs::copy(&src, bin_dir.join(name)).unwrap_or_else(|e| panic!("copy {}: {e}", src.display()));
        bundle
    })
    .clone()
}

/// Builds ag-test-lv2 and puts it in a bundle with its Turtle files.
#[allow(dead_code)]
pub fn test_lv2_bundle() -> PathBuf {
    static P: OnceLock<PathBuf> = OnceLock::new();
    P.get_or_init(|| {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let st = Command::new(cargo).args(["build", "-q", "-p", "ag-test-lv2"]).current_dir(&root).status().expect("run cargo");
        assert!(st.success(), "building ag-test-lv2 failed");
        let target = std::env::var("CARGO_TARGET_DIR").map(PathBuf::from).unwrap_or_else(|_| root.join("target"));
        let lib = format!("{}ag_test_lv2{}", std::env::consts::DLL_PREFIX, std::env::consts::DLL_SUFFIX);
        let dir = std::env::temp_dir().join(format!("ag-test-lv2-{}", std::process::id()));
        let bundle = dir.join("ag-test-gain.lv2");
        std::fs::create_dir_all(&bundle).unwrap();
        let src_dir = root.join("crates/ag-test-lv2/bundle");
        for f in ["plugin.ttl", "presets.ttl"] {
            std::fs::copy(src_dir.join(f), bundle.join(f)).unwrap();
        }
        let manifest = std::fs::read_to_string(src_dir.join("manifest.ttl")).unwrap().replace("ag_test_lv2.so", &lib);
        std::fs::write(bundle.join("manifest.ttl"), manifest).unwrap();
        std::fs::copy(target.join("debug").join(&lib), bundle.join(&lib)).unwrap();
        bundle
    })
    .clone()
}
