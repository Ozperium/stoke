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

#[cfg(unix)]
#[test]
fn invalid_home_requires_an_explicit_ledger_path() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt, process::Command};

    let root = std::env::temp_dir().join(format!("stoke-ledger-home-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir(&root).unwrap();
    let bad_home = root.join(OsString::from_vec(b"home-\xff".to_vec()));
    let cli = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_stoke-cli"));
        cmd.args(["ledger", "status"])
            .current_dir(&root)
            .env("HOME", &bad_home);
        cmd
    };
    for path in [None, Some("")] {
        let mut cmd = cli();
        match path {
            None => cmd.env_remove("STOKE_LEDGER_PATH"),
            Some(path) => cmd.env("STOKE_LEDGER_PATH", path),
        };
        let out = cmd.output().unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("set STOKE_LEDGER_PATH"));
    }
    let configured = root.join("configured.db");
    assert!(cli()
        .env("STOKE_LEDGER_PATH", &configured)
        .output()
        .unwrap()
        .status
        .success());
    assert!(configured.is_file());
    assert!(!root.join(".stoke/ledger.db").exists());
    std::fs::remove_dir_all(&root).unwrap();
}
