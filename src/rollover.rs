//! The state of a weekly rollover (`src/rollover.js`), with the two shapes `session-tracker.js` declares for it.

use std::cell::RefCell;
use std::rc::Rc;

use indexmap::IndexMap;

/// How far a weekly reset must move forward to count as that window rolling over rather than the same window
/// re-reported: the two writers of a reset disagree on precision, a real roll moves it by a week.
pub const ROLLOVER_MIN_JUMP_MS: f64 = 3_600_000.0;

/// Window name to that window's reset, epoch ms.
pub type Windows = IndexMap<String, f64>;

/// What moved an observation off the roll it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldKind {
    /// Traffic was pushed off the account; a serve confirmed under `gen` releases the hold.
    Preemption { r#gen: u64 },
    /// The move that leaves this roll is a move back, so it carries no gen.
    HandBack,
}

/// A rollover reading held for an account traffic left after it rolled, chained newest first.
#[derive(Clone, Debug, PartialEq)]
pub struct Hold {
    pub kind: HoldKind,
    /// The account the held reading was taken on.
    pub idx: i64,
    pub windows: Windows,
    /// The fleet whose reading this preserves.
    pub provider: Option<String>,
    /// The escape still outstanding behind this one.
    pub prev: Option<Box<Hold>>,
}

/// What one sticky choice was last found resting on, and what that account's windows read then.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Observation {
    /// The account the reading was taken on; `None` before one is named.
    pub idx: Option<i64>,
    pub windows: Windows,
    /// The roll this choice was pushed off and has not escaped.
    pub unescaped: Option<Box<Hold>>,
    /// The stamp a confirmation is scoped by.
    pub r#gen: u64,
    pub provider: Option<String>,
    /// The account's windows as they stood when a hold handed this reading back; `None` once it moves.
    pub handed_back: Option<Windows>,
}

/// An observation as both stores share it: changed in place, and compared by identity.
pub type ObservationRef = Rc<RefCell<Observation>>;

/// A sticky choice with no reading taken yet.
pub fn new_observation() -> Observation {
    Observation::default()
}

/// Renumber the rolls held in a chain after an account is removed; `map` returns `None` for the removed account,
/// whose roll is dropped, since handing it back later would hand it to whoever inherited the slot.
pub fn remap_held(held: Option<&Hold>, map: &dyn Fn(i64) -> Option<i64>) -> Option<Box<Hold>> {
    let held = held?;
    let rest = remap_held(held.prev.as_deref(), map);
    match map(held.idx) {
        Some(idx) => Some(Box::new(Hold { idx, prev: rest, ..held.clone_head() })),
        None => rest,
    }
}

/// The newest roll in the chain that `matches`.
pub fn find_held(held: Option<&Hold>, matches: impl Fn(&Hold) -> bool) -> Option<&Hold> {
    let mut next = held;
    while let Some(hold) = next {
        if matches(hold) {
            return Some(hold);
        }
        next = hold.prev.as_deref();
    }
    None
}

/// The chain without the roll owed to `idx`.
pub fn drop_held(held: Option<&Hold>, idx: i64) -> Option<Box<Hold>> {
    let held = held?;
    let rest = drop_held(held.prev.as_deref(), idx);
    if held.idx == idx { rest } else { Some(Box::new(Hold { prev: rest, ..held.clone_head() })) }
}

impl Hold {
    /// This roll without the chain behind it.
    fn clone_head(&self) -> Hold {
        Hold {
            kind: self.kind,
            idx: self.idx,
            windows: self.windows.clone(),
            provider: self.provider.clone(),
            prev: None,
        }
    }
}
