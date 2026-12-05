//! Front-door flock observations. Publish only after all admission locks on
//! the thread are closed, including the internal lock of a removable attempt.

use super::{micros, read_history, record_history};
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::time::Instant;

const HISTORY: &str = "admission-lock-cost.json";

macro_rules! phases {
    ($($phase:ident => $label:literal),+ $(,)?) => {
        #[derive(Clone, Copy, Debug)]
        pub enum Phase { $($phase),+ }

        const PHASES: &[(Phase, &str)] = &[$((Phase::$phase, $label)),+];
    };
}

phases! {
    Control => "control and queue",
    Selection => "slot selection",
    Prelock => "prelock preparation",
    Sizing => "sizing",
    RootCreation => "root creation",
    BargeHold => "Barge holds",
    PoolWait => "pool lock wait",
    PoolSection => "pool lock section",
    Ledger => "ledger I/O",
    Flush => "flush",
    HoldDrop => "hold cleanup",
    Recovery => "recovery",
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Sample {
    pub micros: u64,
    phases: [u64; PHASES.len()],
    pub walks: usize,
    pub entry_probes: usize,
    pub inventories: usize,
    pub pool_sections: usize,
    pub sizing_passes: usize,
    pub creation_attempts: usize,
    pub control_records: usize,
    pub control_probes: usize,
    pub permit_checks: usize,
}

struct Trace {
    started: Instant,
    changed: Instant,
    phase: Phase,
    sample: Sample,
}

impl Trace {
    fn switch(&mut self, at: Instant, phase: Phase) {
        self.sample.phases[self.phase as usize] += micros(at.duration_since(self.changed));
        self.changed = at;
        self.phase = phase;
    }
}

#[derive(Default)]
struct Active {
    holds: Vec<Trace>,
    completed: Vec<(PathBuf, Sample)>,
    defer_writes: usize,
}

thread_local! {
    static TRACKING: Cell<usize> = const { Cell::new(0) };
    static ACTIVE: RefCell<Active> = RefCell::new(Active::default());
}

/// Scope persistent samples to slot acquisition and return. Other callers
/// use the same control lock for operations that must leave no files behind.
#[must_use]
pub struct Tracking(std::marker::PhantomData<*const ()>);

pub fn track() -> Tracking {
    TRACKING.with(|depth| depth.set(depth.get() + 1));
    Tracking(std::marker::PhantomData)
}

impl Drop for Tracking {
    fn drop(&mut self) {
        TRACKING.with(|depth| depth.set(depth.get() - 1));
    }
}

#[derive(Debug)]
pub(crate) struct Hold {
    control: PathBuf,
    started: Instant,
}

impl Hold {
    pub(crate) fn start(control: &Path) -> Option<Self> {
        if TRACKING.get() == 0 {
            return None;
        }
        let started = Instant::now();
        ACTIVE.with(|active| {
            active.borrow_mut().holds.push(Trace {
                started,
                changed: started,
                phase: Phase::Control,
                sample: Sample::default(),
            });
        });
        Some(Self {
            control: control.to_owned(),
            started,
        })
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let released = Instant::now();
        ACTIVE.with(|active| {
            let mut active = active.borrow_mut();
            let Some(index) = active
                .holds
                .iter()
                .position(|hold| hold.started == self.started)
            else {
                return;
            };
            let mut trace = active.holds.remove(index);
            trace.switch(released, trace.phase);
            trace.sample.micros = micros(released.duration_since(trace.started));
            active
                .completed
                .push((std::mem::take(&mut self.control), trace.sample));
        });
        publish_completed();
    }
}

/// A pool lock can outlive the admission lock at the claim handoff.
pub(super) struct DeferWrites;

pub(super) fn defer_writes() -> DeferWrites {
    ACTIVE.with(|active| active.borrow_mut().defer_writes += 1);
    DeferWrites
}

impl Drop for DeferWrites {
    fn drop(&mut self) {
        ACTIVE.with(|active| active.borrow_mut().defer_writes -= 1);
        publish_completed();
    }
}

fn publish_completed() {
    let completed = ACTIVE.with(|active| {
        let mut active = active.borrow_mut();
        if active.defer_writes == 0 && active.holds.is_empty() {
            std::mem::take(&mut active.completed)
        } else {
            Vec::new()
        }
    });
    for (control, sample) in completed {
        if let Err(error) = record_history(&control, HISTORY, sample) {
            eprintln!("oxide: admission lock cost could not be recorded ({error})");
        }
    }
}

#[must_use]
pub struct Span(Vec<(Instant, Phase)>);

pub fn span(phase: Phase) -> Span {
    ACTIVE.with(|active| {
        let mut active = active.borrow_mut();
        let now = Instant::now();
        Span(
            active
                .holds
                .iter_mut()
                .map(|trace| {
                    let previous = trace.phase;
                    trace.switch(now, phase);
                    (trace.started, previous)
                })
                .collect(),
        )
    })
}

impl Drop for Span {
    fn drop(&mut self) {
        if self.0.is_empty() {
            return;
        }
        ACTIVE.with(|active| {
            let now = Instant::now();
            for trace in &mut active.borrow_mut().holds {
                if let Some((_, previous)) =
                    self.0.iter().find(|(started, _)| *started == trace.started)
                {
                    trace.switch(now, *previous);
                }
            }
        });
    }
}

pub fn count(action: impl Fn(&mut Sample)) {
    ACTIVE.with(|active| {
        for trace in &mut active.borrow_mut().holds {
            action(&mut trace.sample);
        }
    });
}

#[allow(
    clippy::cast_precision_loss,
    reason = "Diagnostic timings are rounded to one decimal place"
)]
pub fn recorded(pool: &Path) -> Result<Option<String>, String> {
    let history = samples(pool)?;
    let Some(slowest) = history.iter().max_by_key(|sample| sample.micros) else {
        return Ok(None);
    };
    let phases = PHASES
        .iter()
        .filter_map(|&(phase, label)| {
            let us = slowest.phases[phase as usize];
            (us != 0).then(|| format!("{label} {:.1} ms", us as f64 / 1000.0))
        })
        .collect::<Vec<_>>()
        .join(", ");
    let max = |get: fn(&Sample) -> usize| history.iter().map(get).max().unwrap_or(0);
    Ok(Some(format!(
        "recent admission-lock maxima ({} holds): {:.1} ms ({phases}), byte walks {}, entry probes {}, inventory operations {}, control records {}, control probes {}, permit checks {}",
        history.len(), slowest.micros as f64 / 1000.0,
        max(|s| s.walks), max(|s| s.entry_probes), max(|s| s.inventories),
        max(|s| s.control_records), max(|s| s.control_probes), max(|s| s.permit_checks),
    )))
}

pub fn samples(pool: &Path) -> Result<Vec<Sample>, String> {
    read_history(&pool.join(super::MANAGED_NAME), HISTORY)
}
