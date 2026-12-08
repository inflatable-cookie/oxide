use std::path::Path;

use crate::test_fixture::{checked_base, temp_dir};

#[test]
fn fixture_base_refuses_empty_relative_nonexistent_and_checkout_paths() {
    let variable = "OXIDE_TEST_INTERNAL_ROOT";
    let nonexistent = temp_dir().join(format!(
        "oxide-fixture-root-does-not-exist-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos())
    ));

    for base in [
        Path::new(""),
        Path::new("relative-fixture-root"),
        nonexistent.as_path(),
        Path::new(env!("CARGO_MANIFEST_DIR")),
    ] {
        let error = checked_base(variable, base).unwrap_err();
        assert!(error.contains(variable), "missing variable in {error:?}");
    }
}

#[test]
fn fixture_base_accepts_an_existing_absolute_path_outside_the_checkout() {
    let base = temp_dir();
    let checked = checked_base("TMPDIR", &base).unwrap();
    assert_eq!(checked, base);
}
