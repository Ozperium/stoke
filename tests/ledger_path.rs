#[cfg(unix)]
#[test]
fn invalid_configured_ledger_path_is_rejected_without_using_default() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt, process::Command};

    let root = std::env::temp_dir().join(format!("stoke-ledger-path-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir(&root).unwrap();
    let configured = root.join(OsString::from_vec(b"ledger-\xff.db".to_vec()));
    for bin in [env!("CARGO_BIN_EXE_stoke-cli"), env!("CARGO_BIN_EXE_stoke")] {
        let output = Command::new(bin)
            .args(["ledger", "status"])
            .env("HOME", &root)
            .env("STOKE_LEDGER_PATH", &configured)
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "{bin} accepted a path it cannot use"
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains("STOKE_LEDGER_PATH"));
        assert!(!root.join(".stoke/ledger.db").exists(), "used default path");
    }
    std::fs::remove_dir_all(&root).unwrap();
}
