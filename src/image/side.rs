//! A job's renditions side by side: the job's own thread builds them and
//! borrows free worker slots to build more at once. What decides a file's
//! bytes (its pixels, its plan entry, where its anchor's search ended) does
//! not depend on which thread builds it or when, so the files are the same
//! whatever the number of slots.

use std::collections::VecDeque;
use std::num::NonZero;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::Scope;

use super::Rendition;
use super::render::Start;
use crate::error::{Error, Result};
use crate::frame::Frame;
use crate::plan::{Crop, Planned};

/// Bytes a pixel of a rendition holds while it is built beside others:
/// the 56 of section 12.1's bound (D-051) for the resized frame, the
/// encoder and the metric, and 16 for the source's planes the metric keeps
/// across the search.
pub(crate) const RENDITION_BYTES_PER_PIXEL: u64 = 72;

/// Extra worker slots a job may borrow, one for each rendition built
/// beside its own thread.
pub(crate) trait Slots: Sync {
    /// A slot for one more rendition that holds `memory` bytes while it is
    /// built: given when a worker is free, no other job waits for one, and
    /// the memory fits. Dropping the guard gives it back.
    fn borrow(&self, memory: u64) -> Option<Box<dyn Send + '_>>;
}

/// No extra slots: one rendition at a time, on the job's thread.
pub(crate) struct Alone;

impl Slots for Alone {
    fn borrow(&self, _: u64) -> Option<Box<dyn Send + '_>> {
        None
    }
}

/// The cores of this machine, for a call with no queue: a thread for each
/// logical core besides the caller's, within `memory`.
pub(crate) struct Cores {
    free: Mutex<(usize, u64)>,
}

impl Cores {
    pub(crate) fn new(memory: u64) -> Self {
        let cores = std::thread::available_parallelism().map_or(1, NonZero::get);
        Self::with(cores - 1, memory)
    }

    pub(crate) fn with(threads: usize, memory: u64) -> Self {
        Self {
            free: Mutex::new((threads, memory)),
        }
    }
}

struct Core<'a> {
    cores: &'a Cores,
    memory: u64,
}

impl Drop for Core<'_> {
    fn drop(&mut self) {
        let mut free = lock(&self.cores.free);
        free.0 += 1;
        free.1 = free.1.saturating_add(self.memory);
    }
}

impl Slots for Cores {
    fn borrow(&self, memory: u64) -> Option<Box<dyn Send + '_>> {
        let mut free = lock(&self.free);
        if free.0 == 0 || free.1 < memory {
            return None;
        }
        free.0 -= 1;
        free.1 -= memory;
        Some(Box::new(Core {
            cores: self,
            memory,
        }))
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Memory a rendition holds while it is built.
pub(crate) fn rendition_memory(p: &Planned) -> u64 {
    u64::from(p.width)
        .saturating_mul(u64::from(p.height))
        .saturating_mul(RENDITION_BYTES_PER_PIXEL)
}

/// One resized frame, shared by the outputs of its crop and size (one per
/// format), made by the first that needs it and dropped after the last.
struct Sized {
    key: (Crop, u32, u32),
    frame: Mutex<Option<Arc<Frame<u16>>>>,
}

struct State {
    /// Outputs that may start: their anchor is built, or they have none.
    ready: VecDeque<usize>,
    /// For each output, the outputs that wait for it as their anchor.
    waiting: Vec<Vec<usize>>,
    /// Outputs not yet finished.
    left: usize,
    /// Outputs still to use each resized frame.
    uses: Vec<usize>,
    starts: Vec<Start>,
    built: Vec<Option<Rendition>>,
    failed: Option<Error>,
}

struct Work<'a, S, B> {
    outputs: &'a [Planned],
    sized_of: Vec<usize>,
    frames: Vec<Sized>,
    state: Mutex<State>,
    changed: Condvar,
    slots: &'a dyn Slots,
    size: S,
    build: B,
    /// The CPU time the helpers used, in nanoseconds, for the job's total.
    helpers_cpu: AtomicU64,
}

/// Build the outputs the plan builds now (and the anchors they start
/// from, deferred or not), side by side as far as `slots` allows. `size`
/// makes an output's resized frame, `build` the rendition from it. The
/// result has the built renditions at their plan positions.
pub(crate) fn build_all<S, B>(
    outputs: &[Planned],
    slots: &dyn Slots,
    size: S,
    build: B,
) -> Result<Vec<Option<Rendition>>>
where
    S: Fn(&Planned) -> Result<Frame<u16>> + Sync,
    B: Fn(&Planned, &Frame<u16>, Start) -> Result<(Rendition, Start)> + Sync,
{
    let n = outputs.len();
    let needed: Vec<bool> = (0..n)
        .map(|i| {
            !outputs[i].deferred || outputs.iter().any(|p| !p.deferred && p.anchor() == Some(i))
        })
        .collect();
    let mut frames: Vec<Sized> = Vec::new();
    let mut sized_of = vec![usize::MAX; n];
    let mut uses = Vec::new();
    for (i, p) in outputs.iter().enumerate().filter(|&(i, _)| needed[i]) {
        let key = (p.crop, p.width, p.height);
        let at = match frames.iter().position(|f| f.key == key) {
            Some(at) => at,
            None => {
                frames.push(Sized {
                    key,
                    frame: Mutex::new(None),
                });
                uses.push(0);
                frames.len() - 1
            }
        };
        sized_of[i] = at;
        uses[at] += 1;
    }
    let mut waiting = vec![Vec::new(); n];
    let mut ready = Vec::new();
    for i in (0..n).filter(|&i| needed[i]) {
        match outputs[i].anchor() {
            Some(a) => waiting[a].push(i),
            None => ready.push(i),
        }
    }
    // The costliest first, so the longest chain (an AVIF anchor, then the
    // largest AVIF) starts as early as it can; ties in plan order.
    let cost = |i: usize| {
        let p = &outputs[i];
        let weight = if p.format == crate::sniff::Format::Avif {
            8
        } else {
            1
        };
        u64::from(p.width) * u64::from(p.height) * weight
    };
    ready.sort_by_key(|&i| (std::cmp::Reverse(cost(i)), i));
    for w in &mut waiting {
        w.sort_by_key(|&i| (std::cmp::Reverse(cost(i)), i));
    }
    let work = Work {
        outputs,
        sized_of,
        frames,
        state: Mutex::new(State {
            ready: ready.into(),
            waiting,
            left: needed.iter().filter(|&&x| x).count(),
            uses,
            starts: vec![Start::default(); n],
            built: (0..n).map(|_| None).collect(),
            failed: None,
        }),
        changed: Condvar::new(),
        slots,
        size,
        build,
        helpers_cpu: AtomicU64::new(0),
    };
    std::thread::scope(|scope| {
        loop {
            let next = {
                let mut st = lock(&work.state);
                loop {
                    if st.failed.is_some() || st.left == 0 {
                        break None;
                    }
                    if let Some(i) = st.ready.pop_front() {
                        break Some(i);
                    }
                    st = work
                        .changed
                        .wait(st)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            };
            let Some(i) = next else { break };
            work.spread(scope);
            work.one(i);
        }
    });
    // The helpers counted their CPU in the job's budget as they went; the
    // job's thread takes it into its total too (the observer reports it).
    crate::limits::charge_counted_cpu_ns(work.helpers_cpu.into_inner());
    let st = work
        .state
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    match st.failed {
        Some(e) => Err(e),
        None => Ok(st.built),
    }
}

impl<'a, S, B> Work<'a, S, B>
where
    S: Fn(&Planned) -> Result<Frame<u16>> + Sync,
    B: Fn(&Planned, &Frame<u16>, Start) -> Result<(Rendition, Start)> + Sync,
{
    /// Start a helper for each ready output while a slot can be borrowed.
    /// A helper builds one output and gives its slot back, so a job that
    /// is waiting gets the next free worker before this one does.
    fn spread<'s>(&'s self, scope: &'s Scope<'s, '_>) {
        loop {
            let i = {
                let st = lock(&self.state);
                match (st.failed.is_some(), st.ready.front()) {
                    (false, Some(&i)) => i,
                    _ => return,
                }
            };
            let Some(slot) = self.slots.borrow(rendition_memory(&self.outputs[i])) else {
                return;
            };
            let taken = {
                let mut st = lock(&self.state);
                if st.ready.front() == Some(&i) {
                    st.ready.pop_front();
                    true
                } else {
                    false
                }
            };
            if !taken {
                // Another thread took it meanwhile: look again.
                drop(slot);
                continue;
            }
            scope.spawn(move || {
                let from = crate::limits::cpu_spent_ns();
                self.one(i);
                drop(slot);
                self.spread(scope);
                if let (Some(a), Some(b)) = (from, crate::limits::cpu_spent_ns()) {
                    self.helpers_cpu
                        .fetch_add(b.saturating_sub(a), Ordering::Relaxed);
                }
            });
        }
    }

    /// Build output `i`, record it, and free the outputs that wait for it.
    fn one(&self, i: usize) {
        let p = &self.outputs[i];
        let at = self.sized_of[i];
        let start = p
            .anchor()
            .map(|a| lock(&self.state).starts[a])
            .unwrap_or_default();
        let made = self.frame(at, p).and_then(|f| (self.build)(p, &f, start));
        let mut st = lock(&self.state);
        st.uses[at] -= 1;
        if st.uses[at] == 0 {
            // The last output of this size: the frame goes now.
            drop(lock(&self.frames[at].frame).take());
        }
        match made {
            Ok((r, next)) => {
                st.starts[i] = next;
                if !p.deferred {
                    st.built[i] = Some(r);
                }
                let freed = std::mem::take(&mut st.waiting[i]);
                st.ready.extend(freed);
            }
            Err(e) => {
                st.failed.get_or_insert(e);
            }
        }
        st.left -= 1;
        self.changed.notify_all();
    }

    /// The resized frame for output `p`, made once for its size.
    fn frame(&self, at: usize, p: &Planned) -> Result<Arc<Frame<u16>>> {
        let mut slot = lock(&self.frames[at].frame);
        if let Some(f) = slot.as_ref() {
            return Ok(Arc::clone(f));
        }
        let f = Arc::new((self.size)(p)?);
        *slot = Some(Arc::clone(&f));
        Ok(f)
    }
}
