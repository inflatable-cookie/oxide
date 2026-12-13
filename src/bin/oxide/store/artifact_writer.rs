//! Advisory publication intent for one live lease, outside the control format.

use super::{control_io, Lease, Record, Store};
use crate::cargo_lock::CheckoutArtifacts;
use crate::graph::Graph;
use oxide_storage::lease::{LedgerSlot, SlotOccupancy};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

const MAX_BYTES: u64 = 4096;
pub(super) const FILE_NAME: &str = "artifact-writer-v1.json";

#[derive(Deserialize, Serialize)]
struct Writer<T = CheckoutArtifacts> {
    lease_id: String,
    artifacts: T,
    // Older markers lack a graph and cannot establish a match.
    graph_fingerprint: String,
}

#[derive(Debug)]
pub(super) struct Marker(PathBuf);

impl Drop for Marker {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Store {
    pub(super) fn note_artifact_writer(
        &self,
        held: &Lease,
        artifacts: &CheckoutArtifacts,
        graph: &Graph,
    ) -> Option<Marker> {
        let dir = self.affinity_dir(held.record);
        let bytes = serde_json::to_vec(&Writer {
            lease_id: held.lease_id.clone(),
            artifacts,
            graph_fingerprint: graph.fingerprint(),
        })
        .ok()?;
        if bytes.len() as u64 > MAX_BYTES {
            return None;
        }
        control_io::atomic_write_private(&dir, FILE_NAME, &bytes).ok()?;
        Some(Marker(dir.join(FILE_NAME)))
    }

    pub(super) fn writes_same_graph(
        &self,
        record: &Record,
        slot: &LedgerSlot,
        artifacts: &CheckoutArtifacts,
        graph_fingerprint: &str,
    ) -> bool {
        if !record.active() || slot.state != SlotOccupancy::Held {
            return false;
        }
        let Some(lease_id) = record.lease_id.as_deref() else {
            return false;
        };
        if slot.lease_id.as_deref() != Some(lease_id) {
            return false;
        }
        let path = self.affinity_dir(record.id).join(FILE_NAME);
        control_io::bounded_read(&path, MAX_BYTES)
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<Writer>(&bytes).ok())
            .is_some_and(|writer| {
                writer.lease_id == lease_id
                    && writer.artifacts == *artifacts
                    && writer.graph_fingerprint == graph_fingerprint
            })
    }
}
