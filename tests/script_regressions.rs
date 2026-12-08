#[path = "common/mod.rs"]
mod common;

mod script_regressions {
    use super::common::TempDir;
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use std::process::Command;

    #[test]
    fn changelog_rejects_incomplete_flags_and_folds_atomically() {
        let temp = TempDir::new("oxide-changelog-regressions").unwrap();
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/changelog.py");
        for flag in ["--repo", "--version", "--date"] {
            let out = Command::new("python3")
                .arg(&script)
                .args(["fold", flag])
                .output()
                .unwrap();
            assert_eq!(
                out.status.code(),
                Some(2),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(!String::from_utf8_lossy(&out.stderr).contains("Traceback"));
        }
        fs::create_dir(temp.path().join("changelog.d")).unwrap();
        fs::write(
            temp.path().join("changelog.d/1-example.fixed.md"),
            "Fixed it.\n",
        )
        .unwrap();
        let path = temp.path().join("CHANGELOG.md");
        let original = "# Changelog\n\n## [Unreleased]\n\n- existing\n";
        fs::write(&path, original).unwrap();
        let run = || {
            Command::new("python3")
                .arg(&script)
                .args(["fold", "--version", "1.0.0", "--repo"])
                .arg(temp.path())
                .output()
                .unwrap()
        };
        assert!(!run().status.success());
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        fs::write(&path, "# Changelog\n\n## [Unreleased]\n").unwrap();
        let before = fs::metadata(&path).unwrap().ino();
        assert!(run().status.success());
        assert_ne!(before, fs::metadata(&path).unwrap().ino());
        assert!(fs::read_to_string(&path).unwrap().contains("Fixed it."));
    }

    #[test]
    fn installer_import_without_home_is_clean() {
        let script =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/oxide-install.py");
        let output = Command::new("python3")
            .args([
                "-c",
                "import runpy,sys; runpy.run_path(sys.argv[1], run_name='installer_test')",
            ])
            .arg(script)
            .env_remove("HOME")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
