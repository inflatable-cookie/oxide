//! Bounded graph history alongside each affinity record. It is advisory and
//! independently versioned so older binaries can still use the control file.

use super::{control_io, Lease, Record, Store};
use crate::graph::{Class, Graph};
use oxide_storage::lease::LedgerSlot;
use serde::{Deserialize, Serialize};

const VERSION: u32 = 1;
const MAX_GRAPHS: usize = 8;
const MAX_HISTORY_BYTES: u64 = 64 * 1024;
pub(super) const FILE_NAME: &str = "build-graphs.json";

#[derive(Serialize, Deserialize)]
struct History {
    version: u32,
    store_id: String,
    slot_id: String,
    incarnation: String,
    checkout: std::path::PathBuf,
    graphs: Vec<GraphUse>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct GraphUse {
    pub fingerprint: String,
    #[serde(flatten)]
    pub graph: Graph,
    pub last_used_ms: u64,
    /// Pool-local release order, independent of wall-clock changes.
    pub use_sequence: u64,
}

/// Use the latest build/run's package selection as publishing affinity.
/// Cargo can keep feature variants of that selection beside one another.
pub(super) fn accepts_publishing_selection(graphs: &[GraphUse], requested: &Graph) -> bool {
    graphs
        .iter()
        .filter(|entry| entry.graph.class == Class::BuildRun)
        .max_by_key(|entry| entry.use_sequence)
        .is_none_or(|entry| requested.same_package_selection(&entry.graph))
}

impl Store {
    fn read_graphs(
        &self,
        record: &Record,
        store_id: &str,
        slot_id: &str,
        incarnation: &str,
    ) -> Vec<GraphUse> {
        let path = self.affinity_dir(record.id).join(FILE_NAME);
        let Some(history) = control_io::bounded_read(&path, MAX_HISTORY_BYTES)
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<History>(&bytes).ok())
        else {
            return Vec::new();
        };
        if history.version != VERSION
            || history.store_id != store_id
            || history.slot_id != slot_id
            || history.incarnation != incarnation
            || record.checkout.as_ref() != Some(&history.checkout)
            || history.graphs.len() > MAX_GRAPHS
            || history.graphs.iter().any(|entry| {
                entry.use_sequence > record.last_used
                    || entry.fingerprint != entry.graph.fingerprint()
            })
        {
            return Vec::new();
        }
        history.graphs
    }

    pub(super) fn slot_graphs(
        &self,
        record: &Record,
        store_id: &str,
        slot: &LedgerSlot,
    ) -> Vec<GraphUse> {
        self.read_graphs(record, store_id, &slot.slot_id, &slot.incarnation)
    }

    // Called after the control write and after dropping admission. The lease
    // still holds the record lock, so another release cannot race this one.
    pub(super) fn record_graph(&self, held: &Lease, record: &Record, graph: Graph) {
        let Some(checkout) = record.checkout.clone() else {
            return;
        };
        let Some(last_used_ms) = record.last_used_ms else {
            return;
        };
        let mut graphs = self.read_graphs(record, &held.store_id, &held.slot_id, &held.incarnation);
        let fingerprint = graph.fingerprint();
        graphs.retain(|entry| entry.fingerprint != fingerprint);
        graphs.insert(
            0,
            GraphUse {
                fingerprint,
                graph,
                last_used_ms,
                use_sequence: record.last_used,
            },
        );
        graphs.truncate(MAX_GRAPHS);
        let mut history = History {
            version: VERSION,
            store_id: held.store_id.clone(),
            slot_id: held.slot_id.clone(),
            incarnation: held.incarnation.clone(),
            checkout,
            graphs,
        };
        let dir = self.affinity_dir(record.id);
        // Very large selections may be useful to Cargo without fitting in
        // history. Keep the previous history if even the newest cannot fit.
        while let Ok(bytes) = serde_json::to_vec(&history) {
            if bytes.len() as u64 <= MAX_HISTORY_BYTES {
                let _ = control_io::stage_private_write(&dir, FILE_NAME, &bytes)
                    .and_then(control_io::StagedWrite::publish)
                    .and_then(control_io::Published::sync);
                break;
            }
            if history.graphs.len() == 1 {
                break;
            }
            history.graphs.pop();
        }
    }
}
