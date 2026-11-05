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
        let st = Command::new(cargo)
            .args(["build", "-q", "-p", "ag-test-clap"])
            .current_dir(&root)
            .status()
            .expect("run cargo");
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
