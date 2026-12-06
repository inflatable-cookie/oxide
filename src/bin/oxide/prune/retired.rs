//! Compact identity evidence for paths that outlive their index rows.

use super::{ensure_private_dir, registry_dir, sha256_hex, store, sync_directory};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::Path;

#[derive(PartialEq, serde::Deserialize, serde::Serialize)]
pub(super) enum Identity {
    Barge(String),
    Retired,
}

fn name(root: &Path) -> String {
    sha256_hex(root.as_os_str().as_encoded_bytes())
}

pub(super) fn read(control: &Path, root: &Path) -> Result<Option<Identity>, String> {
    let directory = registry_dir(control).join("retired");
    if store::open_control_directory(&directory)?.is_none() {
        return Ok(None);
    }
    let path = directory.join(name(root));
    let Some(file) = store::private_file(&path, false)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(257)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if bytes.len() > 256 {
        return Err(format!(
            "{} exceeds the output identity record limit",
            path.display()
        ));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| format!("{} is invalid: {error}", path.display()))
}

/// Preserve the Barge ID before eviction releases a pin. A failed eviction
/// still leaves the original Barge ID usable. Positive absence can advance
/// the record to a permanent refusal, even if both markers are copied back.
pub(super) fn remember(control: &Path, root: &Path, id: Option<&str>) -> Result<(), String> {
    let identity = id.map_or(Identity::Retired, |id| Identity::Barge(id.to_owned()));
    let existing = read(control, root)?;
    if existing.as_ref() == Some(&identity) {
        return Ok(());
    }
    let parent = registry_dir(control);
    let directory = parent.join("retired");
    let bytes = serde_json::to_vec(&identity).map_err(|error| error.to_string())?;
    if let Some(existing) = existing {
        if identity == Identity::Retired {
            return store::atomic_write_private(&directory, &name(root), &bytes)
                .map_err(|error| format!("cannot mark {} retired: {error}", root.display()));
        }
        return check_existing(root, &existing, &identity);
    }
    ensure_private_dir(&directory)?;
    sync_directory(&parent)?;
    if bytes.len() > 256 {
        return Err("the old output identity exceeds its record limit".to_owned());
    }
    let leaf = name(root);
    let temp = crate::outputs::stage_private_file(&directory, &leaf, &bytes)?;
    // Commit the synced record once. Concurrent observations can agree with
    // it or retire it, but can never put an earlier Barge ID back.
    let publish = fs::hard_link(&temp, directory.join(&leaf));
    let _ = fs::remove_file(&temp);
    match publish {
        Ok(()) => sync_directory(&directory),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            let existing = read(control, root)?.ok_or("the old output identity disappeared")?;
            if identity == Identity::Retired && existing != identity {
                store::atomic_write_private(&directory, &leaf, &bytes)
                    .map_err(|error| format!("cannot mark {} retired: {error}", root.display()))
            } else {
                check_existing(root, &existing, &identity)?;
                sync_directory(&directory)
            }
        }
        Err(error) => Err(format!(
            "cannot record the old identity of {}: {error}",
            root.display()
        )),
    }
}

fn check_existing(root: &Path, existing: &Identity, expected: &Identity) -> Result<(), String> {
    if existing == expected {
        return Ok(());
    }
    Err(format!(
        "{} has a different retired output identity; retained",
        root.display()
    ))
}
