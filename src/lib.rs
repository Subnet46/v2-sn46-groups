//! Pure: a provider's keys in one proxy, grouped by the limit they share, with what each group can
//! carry learned from the provider's answers (GRILL Q1, decision R1). No clock, no I/O: the time
//! is an argument, so every rule is deterministic and fuzzable.
//!
//! - Each key starts as its own group, at the provider's starting capacity (`sn46-providers`).
//! - Congestion is a refusal (429, account busy), or late first tokens on [`SLOW_CUT_AT`] of the
//!   group's last [`SLOW_WINDOW`] calls (the provider queues them): it cuts the group to three
//!   quarters of what it carries, never below one, and a slow cut never below half its capacity; at
//!   most once per [`CUT_GAP_MS`] and only for a call sent since the group's last cut (its
//!   generation), so the calls of one overload cut once, not once each. One late call alone is a
//!   long prompt or a slow moment, not a queue: it cuts nothing (prod re-test of 7 Dec, where
//!   single late calls in an opening burst held Engy keys near 34 while one such key carried 229 at
//!   the same latency). Calls are counted as their first tokens come ([`Pool::on_time`],
//!   [`Pool::slow`]). A refusal also closes the refused key for the provider's Retry-After, or for
//!   2 s doubling to 60 s.
//! - [`GROW_HOLD_MS`] after its last congestion signal (a refusal, a stale one included, or late
//!   calls at the cut share), each fast success of a full group grows it by an eighth of its
//!   capacity (at least one), up to the provider's maximum.
//! - Two groups merge when, [`MERGE_AFTER`] times within ten minutes, a key of one is refused
//!   within a second of a key of the other while the two together carried less than their
//!   capacities: they share a limit. The merged group keeps the larger capacity, not the sum.
//!   Groups never split within a boot; what was learned is lost on a restart (accepted).
//! - A key refused as unauthorised or unpaid (401, 402, 403) is dead for ten minutes.
//! - The next request goes to an open, live key whose group has room: one of the group the router
//!   asked for when that group has such a key ([`Wish::group`]: a provider's prompt cache belongs
//!   to the account, so the router's choice of group is where the conversation's cache is), and in
//!   it the key the conversation hashes to ([`Wish::conversation`]: some providers cache per key).
//!   Otherwise, and without a wish, the key with the fewest in flight; among equals, the one
//!   refused longest ago, then the lowest index. A key whose account is about to run dry is skipped
//!   ([`runway`], ADR 0027).
#![forbid(unsafe_code)]

pub mod runway;

/// Most keys a proxy holds per provider (`SN46_KEYS_<PROVIDER>`, P4).
pub const KEYS_MAX: usize = 8;
/// Calls of one group closer than this cut it once.
pub const CUT_GAP_MS: u64 = 1_000;
/// How long after a cut a group does not grow.
pub const GROW_HOLD_MS: u64 = 10_000;
/// The last calls of a group whose first tokens are weighed for a slow cut.
pub const SLOW_WINDOW: u32 = 20;
/// Late calls among the last [`SLOW_WINDOW`] that make the group congested: a quarter.
pub const SLOW_CUT_AT: u32 = 5;
/// The first wait after a refusal without Retry-After; doubled on each refusal in a row.
pub const BACKOFF_FIRST_MS: u64 = 2_000;
/// The longest wait after a refusal, Retry-After included.
pub const BACKOFF_MAX_MS: u64 = 60_000;
/// How long a key refused as unauthorised or unpaid stays dead.
pub const DEAD_MS: u64 = 600_000;
/// Two refusals this close are correlated.
pub const CORRELATED_WITHIN_MS: u64 = 1_000;
/// Correlated refusals of a pair of keys needed within [`MERGE_WINDOW_MS`] to merge their groups.
pub const MERGE_AFTER: usize = 3;
pub const MERGE_WINDOW_MS: u64 = 600_000;
/// The largest capacity a group may be given.
pub const CAPACITY_CEILING: u32 = 4_096;

/// A key of one provider in this proxy: its position in `SN46_KEYS_<PROVIDER>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KeyId(u8);

impl KeyId {
    pub const fn new(index: u8) -> Option<Self> {
        if (index as usize) < KEYS_MAX { Some(Self(index)) } else { None }
    }
    pub const fn get(self) -> u8 {
        self.0
    }
    const fn at(self) -> usize {
        self.0 as usize
    }
}

/// How a call through a key ended. `sent` is the group's [`Pool::generation`] when it was chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The provider answered, its first token in time.
    Success,
    /// The provider answered, its first token late. Its lateness was counted when [`Pool::slow`]
    /// was told of it, which every late call is first; here it may complete a slow cut.
    Slow { sent: u32 },
    /// 429 or "account busy", with the provider's Retry-After if it gave one. A refusal counts
    /// whenever it arrives, also after 17 s.
    Refused { retry_after_ms: Option<u64>, sent: u32 },
    /// 401, 402 or 403: the key is unusable for now.
    Dead,
    /// Anything else (a broken connection, a 5xx): the request is released, nothing is learned.
    Failed,
}

/// What the router asked for with a call (ADR 0031). Both are wishes: a call is never refused
/// for them, it goes to another key as it did before there were any.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Wish {
    /// A key of the group the router's slot names: the account that served the conversation.
    pub group: Option<KeyId>,
    /// The conversation's key: within the wished group, the same conversation takes the same key
    /// while that key is open, whatever its load.
    pub conversation: Option<u64>,
}

/// Where the next request goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Key(KeyId),
    /// Every live key's group is full or its key closed: the router gets an immediate `busy`.
    Busy,
    /// No key is alive.
    NoLiveKey,
}

/// What a call taught, for the log (`GroupLearned`, `GroupCapacityChanged`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Learned {
    /// The groups of `kept` and `joined` share a limit; the merged group carries `capacity`.
    Merged { kept: KeyId, joined: KeyId, capacity: u32 },
    /// The capacity of the group named by `group` changed, carrying `in_flight`.
    Capacity { group: KeyId, before: u32, after: u32, in_flight: u32, why: Why },
}

/// Why a capacity changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    Refused,
    Slow,
    Grew,
}

impl Why {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Refused => "refused",
            Self::Slow => "slow",
            Self::Grew => "grew",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PoolError {
    #[error("no key, or more than KEYS_MAX")]
    Keys,
    #[error("a starting capacity of zero, or above the maximum, or a maximum above the ceiling")]
    Capacity,
}

/// One group, as `/v1/state` and `sn46-meta` show it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupView {
    /// The lowest key of the group: its stable name within the provider for this boot.
    pub first: KeyId,
    pub keys: u8,
    pub keys_dead: u8,
    pub capacity: u32,
    pub in_flight: u32,
    /// 0 while one of its live keys is open; else when the first of them opens.
    pub closed_until_ms: u64,
    /// Its live keys, bit `i` for key `i`: the ones whose accounts its runway is (ADR 0027). A
    /// dead key's funded account must not keep a group of dry ones routable.
    pub members: u8,
}

#[derive(Debug, Clone, Copy, Default)]
struct Key {
    /// The lowest key of its group.
    group: u8,
    in_flight: u32,
    closed_until_ms: u64,
    /// The wait the next refusal without Retry-After gets; 0 after a success.
    backoff_ms: u64,
    refused_at_ms: Option<u64>,
    /// At its last refusal: what its group carried (the refused call included) and could carry.
    refused_carrying: u32,
    refused_capacity: u32,
    dead_until_ms: u64,
}

/// A group's own numbers, kept at its lowest key.
#[derive(Debug, Clone, Copy, Default)]
struct Group {
    capacity: u32,
    /// Its last [`SLOW_WINDOW`] ended calls, newest in bit 0: 1 for a late first token.
    late: u32,
    /// Calls counted since the pool began: the next one's sample number (see [`Pool::on_time`]).
    seen: u64,
    /// Raised by every cut and merge: a call sent before it is no evidence against the new size.
    generation: u32,
    last_cut_ms: Option<u64>,
    /// The last congestion signal, a stale one too: growth waits [`GROW_HOLD_MS`] after it, so a
    /// provider that answers some calls fast while it queues the rest never grows.
    congested_ms: Option<u64>,
}

/// A key's place in a choice, lowest first: outside the wished group, how far the conversation
/// hashes from it, its calls in flight, when it was last refused.
type Rank = (bool, u64, u32, Option<u64>);

/// How far `conversation` hashes from key `index`: the smallest of a group's open keys takes it
/// (rendezvous hashing: a key that closes moves only its own conversations).
fn distance(conversation: u64, index: usize) -> u64 {
    // SplitMix64's finaliser over the pair.
    let index = u64::try_from(index).unwrap_or(0).wrapping_add(1);
    let mut z = conversation ^ index.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// The keys of one provider in this proxy.
#[derive(Debug, Clone)]
pub struct Pool {
    keys: Vec<Key>,
    groups: [Group; KEYS_MAX],
    capacity_max: u32,
    /// Times of correlated refusals per pair of keys (lower index first), oldest overwritten.
    pairs: [[Option<u64>; MERGE_AFTER]; KEYS_MAX * KEYS_MAX],
}

impl Pool {
    pub fn new(keys: usize, capacity_start: u32, capacity_max: u32) -> Result<Self, PoolError> {
        if keys == 0 || keys > KEYS_MAX {
            return Err(PoolError::Keys);
        }
        if capacity_start == 0 || capacity_start > capacity_max || capacity_max > CAPACITY_CEILING {
            return Err(PoolError::Capacity);
        }
        let mut pool = Self {
            keys: vec![Key::default(); keys],
            groups: [Group::default(); KEYS_MAX],
            capacity_max,
            pairs: [[None; MERGE_AFTER]; KEYS_MAX * KEYS_MAX],
        };
        for (index, key) in pool.keys.iter_mut().enumerate() {
            key.group = u8::try_from(index).unwrap_or(0);
        }
        for group in pool.groups.iter_mut().take(keys) {
            group.capacity = capacity_start;
        }
        pool.debug_check();
        Ok(pool)
    }

    pub fn keys(&self) -> usize {
        self.keys.len()
    }

    fn key(&self, id: KeyId) -> Key {
        self.keys.get(id.at()).copied().unwrap_or_default()
    }

    fn group_of(&self, id: KeyId) -> u8 {
        self.key(id).group
    }

    fn group(&self, first: u8) -> Group {
        self.groups.get(usize::from(first)).copied().unwrap_or_default()
    }

    fn group_in_flight(&self, first: u8) -> u32 {
        let members = self.keys.iter().filter(|key| key.group == first);
        members.fold(0u32, |sum, key| sum.saturating_add(key.in_flight))
    }

    /// The generation of the group of `id`: kept with a call when it is chosen, given back in its
    /// [`Outcome`] and to [`Pool::slow`].
    pub fn generation(&self, id: KeyId) -> u32 {
        self.group(self.group_of(id)).generation
    }

    fn live(key: &Key, now_ms: u64) -> bool {
        key.dead_until_ms <= now_ms
    }

    fn open(key: &Key, now_ms: u64) -> bool {
        Self::live(key, now_ms) && key.closed_until_ms <= now_ms
    }

    /// Where the next request goes; a chosen key counts it in flight until [`Pool::done`].
    pub fn choose(&mut self, now_ms: u64) -> Choice {
        self.choose_skipping(now_ms, 0)
    }

    /// As [`Pool::choose`], never key `i` when bit `i` of `skip` is set (its account is about to
    /// run dry): `Busy` when only skipped keys could take it.
    pub fn choose_skipping(&mut self, now_ms: u64, skip: u8) -> Choice {
        self.choose_for(now_ms, skip, Wish::default())
    }

    /// As [`Pool::choose_skipping`], with the router's wish: a key of the wished group when one
    /// of them can take the call, and in that group the conversation's key.
    pub fn choose_for(&mut self, now_ms: u64, skip: u8, wish: Wish) -> Choice {
        self.debug_check();
        // A wish naming a key this pool does not have is no wish.
        let wished = wish.group.filter(|id| id.at() < self.keys.len()).map(|id| self.group_of(id));
        if !self.keys.iter().any(|key| Self::live(key, now_ms)) {
            return Choice::NoLiveKey;
        }
        let mut best: Option<(Rank, usize)> = None;
        for (index, key) in self.keys.iter().enumerate() {
            let room = self.group_in_flight(key.group) < self.group(key.group).capacity;
            let skipped =
                u32::try_from(index).ok().and_then(|i| skip.checked_shr(i)).unwrap_or(0) & 1 == 1;
            if !Self::open(key, now_ms) || !room || skipped {
                continue;
            }
            // The wished group first, and in it the conversation's key; then fewest in flight;
            // then refused longest ago (never refused first); then lowest index.
            let outside = wished != Some(key.group);
            let away = match wish.conversation {
                Some(conversation) if !outside => distance(conversation, index),
                _ => 0,
            };
            let rank = (outside, away, key.in_flight, key.refused_at_ms);
            if best.is_none_or(|(held, _)| rank < held) {
                best = Some((rank, index));
            }
        }
        let Some((_, index)) = best else {
            return Choice::Busy;
        };
        let Some(key) = self.keys.get_mut(index) else {
            return Choice::Busy;
        };
        key.in_flight = key.in_flight.saturating_add(1);
        let chosen = KeyId(u8::try_from(index).unwrap_or(0));
        let first = self.group_of(chosen);
        debug_assert!(self.group_in_flight(first) <= self.group(first).capacity);
        Choice::Key(chosen)
    }

    /// A call through `id` ended. Returns what it taught, if anything.
    pub fn done(&mut self, id: KeyId, outcome: Outcome, now_ms: u64) -> Option<Learned> {
        self.debug_check();
        let first = self.group_of(id);
        let in_flight = self.group_in_flight(first);
        debug_assert!(self.key(id).in_flight > 0, "done for a call that was never chosen");
        let learned = match outcome {
            Outcome::Success => self.succeeded(id, in_flight >= self.group(first).capacity, now_ms),
            Outcome::Slow { sent } => {
                self.answered(id);
                self.slow_cut(first, sent, now_ms)
            }
            Outcome::Refused { retry_after_ms, sent } => {
                // The merge test weighs what the group could carry before this refusal cut it.
                let capacity = self.group(first).capacity;
                let cut = self.cut(first, sent, Why::Refused, now_ms);
                self.refused(id, retry_after_ms, capacity, now_ms).or(cut)
            }
            Outcome::Dead => {
                if let Some(key) = self.keys.get_mut(id.at()) {
                    key.dead_until_ms = now_ms.saturating_add(DEAD_MS);
                }
                None
            }
            Outcome::Failed => None,
        };
        if let Some(key) = self.keys.get_mut(id.at()) {
            key.in_flight = key.in_flight.saturating_sub(1);
        }
        self.debug_check();
        learned
    }

    /// A call through `id`, still in flight, got its first token late (or none by its bound): the
    /// provider may be queueing it. Counted once, now, among the group's last calls, so a late
    /// call the router gives up on still counts; a slow cut may follow without ending the call.
    pub fn slow(&mut self, id: KeyId, sent: u32, now_ms: u64) -> Option<Learned> {
        debug_assert!(self.key(id).in_flight > 0, "slow for a call that was never chosen");
        let first = self.group_of(id);
        self.record(first, true);
        let learned = self.slow_cut(first, sent, now_ms);
        self.debug_check();
        learned
    }

    /// A call through `id`, still in flight, got its first token in time. Counted once, now, among
    /// the group's last calls: at the same point in a call as a late one, so long answers still
    /// streaming do not leave only the late calls counted.
    /// Returns the call's sample number, for [`Pool::late_after_all`].
    pub fn on_time(&mut self, id: KeyId) -> u64 {
        debug_assert!(self.key(id).in_flight > 0, "on time for a call that was never chosen");
        let first = self.group_of(id);
        let sample = self.group(first).seen;
        self.record(first, false);
        sample
    }

    /// A call through `id` counted [`Pool::on_time`] as `sample` turned out late after all (the
    /// provider's own count of the prompt it read): that sample becomes late, so the call is
    /// counted once. A sample that has left the window, or a group merged since, changes nothing.
    /// A slow cut may follow, as after [`Pool::slow`].
    pub fn late_after_all(
        &mut self,
        id: KeyId,
        sample: u64,
        sent: u32,
        now_ms: u64,
    ) -> Option<Learned> {
        debug_assert!(self.key(id).in_flight > 0, "late for a call that was never chosen");
        let first = self.group_of(id);
        let group = self.groups.get_mut(usize::from(first))?;
        let age = group.seen.checked_sub(sample).and_then(|newer| newer.checked_sub(1));
        let age = age.filter(|age| *age < u64::from(SLOW_WINDOW))?;
        let bit = u32::try_from(age).ok().and_then(|age| 1u32.checked_shl(age));
        group.late |= bit.unwrap_or(0);
        let learned = self.slow_cut(first, sent, now_ms);
        self.debug_check();
        learned
    }

    /// Notes a call of group `first` among its last [`SLOW_WINDOW`]: late, or answered in time.
    fn record(&mut self, first: u8, late: bool) {
        if let Some(group) = self.groups.get_mut(usize::from(first)) {
            let window = 1u32.checked_shl(SLOW_WINDOW).map_or(u32::MAX, |w| w.wrapping_sub(1));
            group.late = (group.late.wrapping_shl(1) | u32::from(late)) & window;
            group.seen = group.seen.saturating_add(1);
        }
    }

    /// Cuts group `first` for late first tokens once [`SLOW_CUT_AT`] of its last calls were late.
    fn slow_cut(&mut self, first: u8, sent: u32, now_ms: u64) -> Option<Learned> {
        if self.group(first).late.count_ones() < SLOW_CUT_AT {
            return None;
        }
        self.cut(first, sent, Why::Slow, now_ms)
    }

    /// Cuts group `first` to three quarters of what it carries, never below one (for late calls,
    /// never below half its capacity), unless the call was sent before its last cut or the last cut
    /// was under [`CUT_GAP_MS`] ago.
    fn cut(&mut self, first: u8, sent: u32, why: Why, now_ms: u64) -> Option<Learned> {
        let in_flight = self.group_in_flight(first);
        let group = self.groups.get_mut(usize::from(first))?;
        group.congested_ms = Some(group.congested_ms.map_or(now_ms, |at| at.max(now_ms)));
        let recent = group.last_cut_ms.is_some_and(|at| now_ms.saturating_sub(at) < CUT_GAP_MS);
        if sent != group.generation || recent {
            return None;
        }
        let before = group.capacity;
        let floor = if why == Why::Slow { before.div_ceil(2) } else { 0 };
        let after = (u64::from(before.min(in_flight)) * 3 / 4).max(u64::from(floor)).max(1);
        let after = u32::try_from(after).unwrap_or(before).min(before);
        group.generation = group.generation.wrapping_add(1);
        group.last_cut_ms = Some(now_ms);
        group.capacity = after;
        (after < before).then_some(Learned::Capacity {
            group: KeyId(first),
            before,
            after,
            in_flight,
            why,
        })
    }

    fn answered(&mut self, id: KeyId) {
        if let Some(key) = self.keys.get_mut(id.at()) {
            key.backoff_ms = 0;
        }
    }

    fn succeeded(&mut self, id: KeyId, full: bool, now_ms: u64) -> Option<Learned> {
        self.answered(id);
        let first = self.group_of(id);
        let in_flight = self.group_in_flight(first);
        let capacity_max = self.capacity_max;
        let group = self.groups.get_mut(usize::from(first))?;
        let held = group.congested_ms.is_some_and(|at| now_ms.saturating_sub(at) < GROW_HOLD_MS);
        if !full || held || group.capacity >= capacity_max {
            return None;
        }
        let before = group.capacity;
        group.capacity = before.saturating_add((before / 8).max(1)).min(capacity_max);
        Some(Learned::Capacity {
            group: KeyId(first),
            before,
            after: group.capacity,
            in_flight,
            why: Why::Grew,
        })
    }

    fn refused(
        &mut self,
        id: KeyId,
        retry_after_ms: Option<u64>,
        capacity: u32,
        now_ms: u64,
    ) -> Option<Learned> {
        let carrying = self.group_in_flight(self.group_of(id));
        if let Some(key) = self.keys.get_mut(id.at()) {
            let backoff = key.backoff_ms.clamp(BACKOFF_FIRST_MS, BACKOFF_MAX_MS);
            let wait = retry_after_ms.map_or(backoff, |after| after.min(BACKOFF_MAX_MS));
            // Never shorter than a cooldown already running: a later refusal of a call that was
            // in flight with a shorter Retry-After must not reopen the key early (Codex pass 7).
            key.closed_until_ms = key.closed_until_ms.max(now_ms.saturating_add(wait));
            key.backoff_ms = backoff.saturating_mul(2).min(BACKOFF_MAX_MS);
            key.refused_at_ms = Some(now_ms);
            key.refused_carrying = carrying;
            key.refused_capacity = capacity;
        }
        self.correlate(id, now_ms)
    }

    /// Notes the refusal of `id` against every key of another group refused within a second, when
    /// the two groups, each at its own refusal, carried less together than they could: refusals
    /// that load does not explain. Merges a pair seen [`MERGE_AFTER`] times.
    fn correlate(&mut self, id: KeyId, now_ms: u64) -> Option<Learned> {
        let mine = self.group_of(id);
        let me = self.key(id);
        for other in 0..self.keys.len() {
            let other = KeyId(u8::try_from(other).unwrap_or(0));
            let theirs = self.group_of(other);
            let them = self.key(other);
            let Some(refused_at) = them.refused_at_ms else { continue };
            if theirs == mine || now_ms.abs_diff(refused_at) > CORRELATED_WITHIN_MS {
                continue;
            }
            let carried = me.refused_carrying.saturating_add(them.refused_carrying);
            let could = me.refused_capacity.saturating_add(them.refused_capacity);
            if carried >= could {
                continue;
            }
            if self.note_pair(id, other, now_ms) {
                return Some(self.merge(id, other));
            }
        }
        None
    }

    /// Records a correlated refusal of the pair; whether it now has [`MERGE_AFTER`] in the window.
    fn note_pair(&mut self, a: KeyId, b: KeyId, now_ms: u64) -> bool {
        let (low, high) = if a < b { (a, b) } else { (b, a) };
        let Some(times) =
            self.pairs.get_mut(low.at().saturating_mul(KEYS_MAX).saturating_add(high.at()))
        else {
            return false;
        };
        // An empty slot first (`None` orders below every time), else the oldest.
        let oldest = times.iter_mut().min_by_key(|time| **time);
        if let Some(slot) = oldest {
            *slot = Some(now_ms);
        }
        let recent =
            times.iter().flatten().filter(|time| now_ms.saturating_sub(**time) <= MERGE_WINDOW_MS);
        recent.count() >= MERGE_AFTER
    }

    /// Joins the group of `b` into the group of `a` (under the lower of their first keys).
    fn merge(&mut self, a: KeyId, b: KeyId) -> Learned {
        let (ga, gb) = (self.group_of(a), self.group_of(b));
        let (kept, joined) = if ga < gb { (ga, gb) } else { (gb, ga) };
        let (k, j) = (self.group(kept), self.group(joined));
        let capacity = k.capacity.max(j.capacity);
        for key in self.keys.iter_mut().filter(|key| key.group == joined) {
            key.group = kept;
        }
        if let Some(group) = self.groups.get_mut(usize::from(kept)) {
            // A call sent to either group before the merge is no evidence against the merged one.
            let generation = k.generation.max(j.generation).wrapping_add(1);
            let last_cut_ms = k.last_cut_ms.max(j.last_cut_ms);
            let congested_ms = k.congested_ms.max(j.congested_ms);
            // Every sample of either group leaves the window with the calls counted in it.
            let seen = k.seen.max(j.seen).saturating_add(u64::from(SLOW_WINDOW));
            *group = Group { capacity, late: 0, seen, generation, last_cut_ms, congested_ms };
        }
        if let Some(group) = self.groups.get_mut(usize::from(joined)) {
            *group = Group::default();
        }
        // Every record is spent: the groups changed, so the next merge needs evidence of its own.
        self.pairs = [[None; MERGE_AFTER]; KEYS_MAX * KEYS_MAX];
        self.debug_check();
        Learned::Merged { kept: KeyId(kept), joined: KeyId(joined), capacity }
    }

    /// The groups, lowest first key first.
    pub fn groups(&self, now_ms: u64) -> Vec<GroupView> {
        let mut views = Vec::new();
        for (index, key) in self.keys.iter().enumerate() {
            if usize::from(key.group) != index {
                continue;
            }
            let members = || self.keys.iter().filter(|other| other.group == key.group);
            let keys = u8::try_from(members().count()).unwrap_or(u8::MAX);
            let dead = members().filter(|other| !Self::live(other, now_ms)).count();
            let open = members().any(|other| Self::open(other, now_ms));
            let mask = self
                .keys
                .iter()
                .enumerate()
                .filter(|(_, other)| other.group == key.group && Self::live(other, now_ms))
                .fold(0u8, |m, (i, _)| {
                    m | 1u8.checked_shl(u32::try_from(i).unwrap_or(8)).unwrap_or(0)
                });
            let reopens = members()
                .filter(|other| Self::live(other, now_ms))
                .map(|other| other.closed_until_ms);
            views.push(GroupView {
                first: KeyId(key.group),
                keys,
                keys_dead: u8::try_from(dead).unwrap_or(u8::MAX),
                capacity: self.group(key.group).capacity,
                in_flight: self.group_in_flight(key.group),
                closed_until_ms: if open { 0 } else { reopens.min().unwrap_or(0) },
                members: mask,
            });
        }
        views
    }

    /// The group of `id` as `sn46-meta` reports it.
    pub fn group_view(&self, id: KeyId, now_ms: u64) -> Option<GroupView> {
        let first = self.group_of(id);
        self.groups(now_ms).into_iter().find(|view| view.first.get() == first)
    }

    pub fn debug_check(&self) {
        debug_assert!(!self.keys.is_empty() && self.keys.len() <= KEYS_MAX);
        debug_assert!(self.capacity_max <= CAPACITY_CEILING);
        for (index, key) in self.keys.iter().enumerate() {
            debug_assert!(usize::from(key.group) <= index, "a group is named by its lowest key");
            let first = self.keys.get(usize::from(key.group));
            debug_assert!(first.is_some_and(|first| first.group == key.group));
            let group = self.group(key.group);
            debug_assert!((1..=self.capacity_max).contains(&group.capacity));
            debug_assert!(key.backoff_ms <= BACKOFF_MAX_MS);
        }
    }
}
