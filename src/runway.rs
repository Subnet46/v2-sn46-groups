//! How long each key's account can keep paying (ADR 0027, ADR 0008 amendment). Pure, like the
//! pool: the proxy feeds it balance reads and 402s with the time, and asks for runways.
//!
//! - Keys of one account share one balance: an account is named by the id its provider's balance
//!   API returns (hashed by the caller), so two keys of one wallet are never counted twice.
//! - Spend is the fall of the balance over the last [`WINDOW_MS`]: what the provider billed, holds
//!   included. A rise is a top-up: the history before it is dropped.
//! - Runway = balance ÷ spend. A balance read longer ago than [`FRESH_MS`] is unknown.
//! - An account whose runway falls under [`CLOSE_SECS`] closes: its keys take no new request. It
//!   reopens only on a top-up, or once its balance would last 2 × [`CLOSE_SECS`] at the spend it
//!   had when it closed (its spend falls to nothing while closed, so today's spend proves nothing).
//! - A 402 reads as a balance of 0.

use crate::{KEYS_MAX, KeyId};

/// Under this runway an account's keys take no new request, and routers leave its group.
pub const CLOSE_SECS: u32 = 600;
/// A read older than this is unknown: the poll runs every 2 minutes, so three were missed.
pub const FRESH_MS: u64 = 360_000;
/// The spend window.
pub const WINDOW_MS: u64 = 900_000;
/// Reads kept per account: one per 2-minute poll over the window, and one spare.
pub const READS_MAX: usize = 9;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Read {
    at_ms: u64,
    micro_usd: u64,
}

/// The spend an account had: a fall of `drop` micro-USD over `over_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Spend {
    drop: u64,
    over_ms: u64,
}

impl Spend {
    /// Seconds `micro_usd` lasts at this spend; `u32::MAX` with no spend.
    fn lasts(self, micro_usd: u64) -> u32 {
        if self.drop == 0 {
            return u32::MAX;
        }
        let secs = u128::from(micro_usd)
            .checked_mul(u128::from(self.over_ms))
            .and_then(|x| x.checked_div(u128::from(self.drop)))
            .map_or(u128::MAX, |x| x / 1_000);
        u32::try_from(secs).unwrap_or(u32::MAX)
    }
}

#[derive(Debug, Clone, Default)]
struct Account {
    id: u64,
    /// Oldest first.
    reads: Vec<Read>,
    /// The spend it had when it closed; `None` while open.
    closed: Option<Spend>,
    /// Its reads and closing spend before the current poll round's first read, with the round's
    /// time: a lower read later in the round replaces that first one against this state.
    before_round: Option<(u64, Vec<Read>, Option<Spend>)>,
}

impl Account {
    fn latest(&self) -> Option<Read> {
        self.reads.last().copied()
    }

    /// The fall from the oldest read in the window to the latest.
    fn spend(&self) -> Option<Spend> {
        let latest = self.latest()?;
        let since = latest.at_ms.saturating_sub(WINDOW_MS);
        let oldest = self.reads.iter().find(|r| r.at_ms >= since)?;
        let over_ms = latest.at_ms.saturating_sub(oldest.at_ms);
        (over_ms > 0)
            .then_some(Spend { drop: oldest.micro_usd.saturating_sub(latest.micro_usd), over_ms })
    }

    /// Runway now: at the closing spend while closed, else at the window's spend. A balance of
    /// 0 has none; a single read with money has an unknown spend (`u32::MAX` once it is spent
    /// from: the next read tells).
    fn runway(&self) -> Option<u32> {
        let latest = self.latest()?;
        if latest.micro_usd == 0 {
            return Some(0);
        }
        match (self.closed, self.spend()) {
            (Some(spend), _) => Some(spend.lasts(latest.micro_usd).min(CLOSE_SECS - 1)),
            (None, Some(spend)) => Some(spend.lasts(latest.micro_usd)),
            (None, None) => Some(u32::MAX),
        }
    }

    fn record(&mut self, read: Read) {
        // An observation older than the latest (a poll that started before a 402 arrived) is
        // stale: it must not reopen what the newer one closed.
        if self.latest().is_some_and(|l| read.at_ms < l.at_ms) {
            return;
        }
        let topped_up = self.latest().is_some_and(|l| read.micro_usd > l.micro_usd);
        if topped_up {
            self.reads.clear();
        }
        if self.reads.len() == READS_MAX {
            self.reads.remove(0);
        }
        self.reads.push(read);
        self.closed = match self.closed {
            Some(_) if topped_up => None,
            Some(at_close) if at_close.lasts(read.micro_usd) >= 2 * CLOSE_SECS => None,
            Some(at_close) => Some(at_close),
            None if read.micro_usd == 0 => {
                Some(self.spend().unwrap_or(Spend { drop: 1, over_ms: 1 }))
            }
            None => self.spend().filter(|s| s.lasts(read.micro_usd) < CLOSE_SECS),
        };
        debug_assert!(self.reads.len() <= READS_MAX);
    }
}

/// The balances behind one provider's keys in this proxy.
#[derive(Debug, Clone)]
pub struct Balances {
    accounts: Vec<Account>,
    /// The index in `accounts` of each key's account, once read.
    of_key: [Option<u8>; KEYS_MAX],
}

impl Balances {
    pub fn new() -> Self {
        Self { accounts: Vec::with_capacity(KEYS_MAX), of_key: [None; KEYS_MAX] }
    }

    fn account_of(&self, key: KeyId) -> Option<&Account> {
        let index = (*self.of_key.get(usize::from(key.get()))?)?;
        self.accounts.get(usize::from(index))
    }

    /// The balance API answered for `key`: `micro_usd` on the account named `account`, in the poll
    /// round that started at `now_ms` (one time for every key of the round).
    pub fn read(&mut self, key: KeyId, account: u64, micro_usd: u64, now_ms: u64) {
        // A key's account can change name (a 402 before its first answer gave it its own): an
        // observation newer than this read moves along, so an older poll's answer cannot reopen
        // it. Taken before the slot is chosen, which may recycle the old account's.
        let carried = self
            .account_of(key)
            .filter(|a| a.id != account)
            .and_then(Account::latest)
            .filter(|l| l.at_ms > now_ms || (l.at_ms == now_ms && l.micro_usd < micro_usd));
        let Some(index) = self.account_index(key, account) else { return };
        if let Some(slot) = self.of_key.get_mut(usize::from(key.get())) {
            *slot = u8::try_from(index).ok();
        }
        if let Some(a) = self.accounts.get_mut(index) {
            // Keys of one account are read in one poll round, all stamped with the round's time,
            // in any order: the account keeps one read per round, the lowest, applied to the state
            // it had before the round, so the order of the round's answers changes nothing.
            match (a.latest(), a.before_round.take()) {
                (Some(l), round) if l.at_ms == now_ms && micro_usd >= l.micro_usd => {
                    a.before_round = round;
                }
                (Some(l), Some((at, reads, closed))) if l.at_ms == now_ms && at == now_ms => {
                    a.reads = reads.clone();
                    a.closed = closed;
                    a.before_round = Some((at, reads, closed));
                    a.record(Read { at_ms: now_ms, micro_usd });
                }
                _ => {
                    a.before_round = Some((now_ms, a.reads.clone(), a.closed));
                    a.record(Read { at_ms: now_ms, micro_usd });
                }
            }
            if let Some(newer) = carried {
                a.record(newer);
            }
        }
    }

    /// Where `account`'s reads go: its slot, a new one, or (all taken) the slot of an account no
    /// other key reads any more, which always exists: eight keys, eight slots.
    fn account_index(&mut self, key: KeyId, account: u64) -> Option<usize> {
        if let Some(index) = self.accounts.iter().position(|a| a.id == account) {
            return Some(index);
        }
        let fresh = Account { id: account, ..Account::default() };
        if self.accounts.len() < KEYS_MAX {
            self.accounts.push(fresh);
            return Some(self.accounts.len().saturating_sub(1));
        }
        let mine = usize::from(key.get());
        let used = |i: usize| {
            self.of_key.iter().enumerate().any(|(k, s)| k != mine && *s == u8::try_from(i).ok())
        };
        let free = (0..self.accounts.len()).find(|i| !used(*i))?;
        *self.accounts.get_mut(free)? = fresh;
        Some(free)
    }

    /// `key` was refused as unpaid (402): its account has nothing left. A key not read yet gets
    /// an account of its own (its index, as for an answer that names none), now empty.
    pub fn unpaid(&mut self, key: KeyId, now_ms: u64) {
        let Some(index) = self.of_key.get(usize::from(key.get())).copied().flatten() else {
            self.read(key, u64::from(key.get()), 0, now_ms);
            return;
        };
        if let Some(a) = self.accounts.get_mut(usize::from(index)) {
            a.record(Read { at_ms: now_ms, micro_usd: 0 });
        }
    }

    /// Seconds `key`'s account lasts, if it was read within [`FRESH_MS`].
    pub fn runway(&self, key: KeyId, now_ms: u64) -> Option<u32> {
        let account = self.account_of(key)?;
        let latest = account.latest()?;
        if now_ms.saturating_sub(latest.at_ms) > FRESH_MS {
            return None;
        }
        account.runway()
    }

    /// The keys whose account is closed and fresh: [`crate::Pool::choose_skipping`] skips them.
    pub fn closed(&self, keys: usize, now_ms: u64) -> u8 {
        let mut mask = 0u8;
        for index in 0..keys.min(KEYS_MAX) {
            let Some(key) = KeyId::new(u8::try_from(index).unwrap_or(u8::MAX)) else { continue };
            if self.runway(key, now_ms).is_some_and(|r| r < CLOSE_SECS) {
                mask |= 1u8.checked_shl(u32::try_from(index).unwrap_or(8)).unwrap_or(0);
            }
        }
        mask
    }

    /// A group's runway: the longest of its keys' (any funded key keeps it serving), unknown if
    /// any of its keys is (that key may be funded); with the time of its oldest read, which is
    /// when it goes stale for routers as for this proxy.
    pub fn group_runway(&self, members: u8, now_ms: u64) -> Option<(u32, u64)> {
        let mut found: Option<(u32, u64)> = None;
        for index in 0..KEYS_MAX {
            if members.checked_shr(u32::try_from(index).unwrap_or(8)).unwrap_or(0) & 1 == 0 {
                continue;
            }
            let key = KeyId::new(u8::try_from(index).unwrap_or(u8::MAX))?;
            let runway = self.runway(key, now_ms)?;
            let at = self.account_of(key)?.latest()?.at_ms;
            found = Some(found.map_or((runway, at), |(r, a)| (r.max(runway), a.min(at))));
        }
        found
    }
}

impl Default for Balances {
    fn default() -> Self {
        Self::new()
    }
}
