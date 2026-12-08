use std::path::Path;

use crate::test_fixture::{checked_base, temp_dir};

#[test]
fn fixture_base_refuses_empty_relative_nonexistent_and_checkout_paths() {
    let nonexistent = temp_dir().join(format!(
        "oxide-fixture-root-does-not-exist-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos())
    ));

    let cases = [
        (Path::new(""), "value is empty"),
        (Path::new("relative-fixture-root"), "path is relative"),
        (nonexistent.as_path(), "path cannot be resolved"),
        (
            Path::new(env!("CARGO_MANIFEST_DIR")),
            "inside the repository checkout",
        ),
    ];
    for (base, reason) in cases {
        for variable in [
            "OXIDE_TEST_INTERNAL_ROOT",
            "OXIDE_TASK_SCRATCH_ROOT",
            "TMPDIR",
        ] {
            let error = checked_base(variable, base).unwrap_err();
            assert!(error.contains(variable), "missing variable in {error:?}");
            assert!(
                error.contains(reason),
                "expected reason {reason:?} in {error:?}"
            );
        }
    }
}

#[test]
fn fixture_base_accepts_an_existing_absolute_path_outside_the_checkout() {
    let base = temp_dir();
    for variable in [
        "OXIDE_TEST_INTERNAL_ROOT",
        "OXIDE_TASK_SCRATCH_ROOT",
        "TMPDIR",
    ] {
        let checked = checked_base(variable, &base).unwrap();
        assert_eq!(checked, base, "variable {variable}");
    }
}
