//! Runway (ADR 0027): one balance per account, spend from its fall, a key closed under ten
//! minutes and reopened only by a top-up or twice the threshold at the spend it closed with.

use sn46_groups::runway::{Balances, CLOSE_SECS, FRESH_MS};
use sn46_groups::{Choice, KeyId, Outcome, Pool};

fn key(index: u8) -> KeyId {
    KeyId::new(index).unwrap()
}

const MIN: u64 = 60_000;
/// One dollar in micro-USD.
const USD: u64 = 1_000_000;

#[test]
fn keys_of_one_account_share_its_balance_and_spend_is_its_fall() {
    let mut b = Balances::new();
    b.read(key(0), 7, 10 * USD, 0);
    b.read(key(1), 7, 10 * USD, 0);
    assert_eq!(b.runway(key(0), 0), Some(u32::MAX), "no spend seen yet");
    // $1 in 2 minutes from the one wallet both keys draw on: $9 lasts 18 minutes.
    b.read(key(0), 7, 9 * USD, 2 * MIN);
    b.read(key(1), 7, 9 * USD, 2 * MIN);
    assert_eq!(b.runway(key(0), 2 * MIN), Some(18 * 60));
    assert_eq!(b.runway(key(1), 2 * MIN), Some(18 * 60), "counted once, not twice");
    assert_eq!(b.runway(key(2), 2 * MIN), None, "a key with no balance API is unknown");
    assert_eq!(b.runway(key(0), 2 * MIN + FRESH_MS + 1), None, "a stale read is unknown");
}

#[test]
fn an_account_closes_under_ten_minutes_and_reopens_only_on_a_top_up() {
    let mut b = Balances::new();
    b.read(key(0), 1, 4 * USD, 0);
    b.read(key(0), 1, 3 * USD, 2 * MIN); // $0.5 a minute: 6 minutes left
    assert_eq!(b.runway(key(0), 2 * MIN), Some(6 * 60));
    assert_eq!(b.closed(2, 2 * MIN), 0b01);
    let mut pool = Pool::new(2, 4, 512).unwrap();
    assert_eq!(pool.choose_skipping(2 * MIN, 0b01), Choice::Key(key(1)), "the other key serves");
    let mut only = Pool::new(1, 4, 512).unwrap();
    assert_eq!(only.choose_skipping(2 * MIN, 0b01), Choice::Busy);
    // Closed, its spend stops; the runway it reports stays at the spend it closed with.
    b.read(key(0), 1, 3 * USD, 4 * MIN);
    b.read(key(0), 1, 3 * USD, 16 * MIN);
    assert!(b.runway(key(0), 16 * MIN).unwrap() < CLOSE_SECS, "idle is not funded");
    // A top-up reopens it.
    b.read(key(0), 1, 50 * USD, 18 * MIN);
    assert_eq!(b.closed(1, 18 * MIN), 0);
    assert_eq!(b.runway(key(0), 18 * MIN), Some(u32::MAX));
}

#[test]
fn a_402_empties_the_account_and_the_group_lasts_as_long_as_its_best_key() {
    let mut b = Balances::new();
    b.read(key(0), 1, 10 * USD, 0);
    b.read(key(1), 2, 20 * USD, 0);
    b.read(key(0), 1, 9 * USD, 2 * MIN);
    b.read(key(1), 2, 19 * USD, 2 * MIN);
    assert_eq!(b.group_runway(0b11, 2 * MIN), Some((38 * 60, 2 * MIN)), "the longer of the two");
    b.unpaid(key(0), 3 * MIN);
    assert_eq!(b.runway(key(0), 3 * MIN), Some(0));
    assert_eq!(b.closed(2, 3 * MIN), 0b01);
    assert_eq!(b.group_runway(0b111, 3 * MIN), None, "key 2 has no balance API: unknown");
    // A group's runway is as old as its oldest read: key 1 was last read at minute 2.
    assert_eq!(b.group_runway(0b11, 3 * MIN).map(|(_, at)| at), Some(2 * MIN));
}

/// A key whose first balance read is a 402 is closed at once (Codex review: it was ignored until
/// a 200 named its account), and accounts no key reads any more give way to new ones.
#[test]
fn a_first_read_402_closes_the_key_and_account_slots_are_reused() {
    let mut b = Balances::new();
    b.unpaid(key(3), 0);
    assert_eq!((b.runway(key(3), 0), b.closed(8, 0)), (Some(0), 0b1000));
    for k in 0..8 {
        b.read(key(k), 100 + u64::from(k), 5 * USD, MIN);
    }
    // Eight keys on eight accounts: key 3's empty one was replaced, and a ninth account fits by
    // taking the slot key 0 left.
    b.read(key(0), 900, 7 * USD, 2 * MIN);
    assert_eq!(b.runway(key(0), 2 * MIN), Some(u32::MAX), "read, no spend yet");
    assert_eq!(b.closed(8, 2 * MIN), 0, "key 3 was funded");
}

/// Eight keys of one account read every round keep one read per round, so the spend is measured
/// over the whole window (Codex review: per-key reads filled the history in one round).
#[test]
fn many_keys_of_one_account_keep_the_whole_window() {
    let mut b = Balances::new();
    for round in 0..8u64 {
        let micro = if round < 7 { 30 * USD } else { 20 * USD };
        for k in 0..8 {
            b.read(key(k), 7, micro, round * 2 * MIN);
        }
    }
    // $10 over 14 minutes: $20 lasts 28 minutes, not the 4 one round's fall would give.
    assert_eq!(b.runway(key(3), 14 * MIN), Some(28 * 60));
}

/// A group's runway is its live keys': a dead key's funded account does not hide dry ones.
#[test]
fn a_dead_key_is_not_a_member_its_group_runway_counts() {
    let mut pool = Pool::new(2, 4, 512).unwrap();
    assert_eq!(pool.choose(0), Choice::Key(key(0)));
    pool.done(key(0), Outcome::Dead, 0);
    let views = pool.groups(1);
    let dead = views.iter().find(|v| v.first == key(0)).unwrap();
    assert_eq!((dead.keys, dead.keys_dead, dead.members), (1, 1, 0));
    let live = views.iter().find(|v| v.first == key(1)).unwrap();
    assert_eq!(live.members, 0b10);
    let mut b = Balances::new();
    b.read(key(0), 1, 100 * USD, 0);
    assert_eq!(b.group_runway(dead.members, 1), None, "no live key: nothing to report");
}

/// A poll that started before a 402 arrived answers late with the old balance: it is older than
/// the 402 and must not reopen the account as if topped up (Codex review, pass 2).
#[test]
fn a_poll_older_than_a_402_does_not_reopen_the_account() {
    let mut b = Balances::new();
    b.read(key(0), 1, 10 * USD, 0);
    b.read(key(0), 1, 9 * USD, 2 * MIN);
    b.unpaid(key(0), 5 * MIN);
    b.read(key(0), 1, 9 * USD, 4 * MIN);
    assert_eq!((b.runway(key(0), 5 * MIN), b.closed(1, 5 * MIN)), (Some(0), 0b1), "still empty");
    // The next round started after the 402: money there is a top-up.
    b.read(key(0), 1, 9 * USD, 6 * MIN);
    assert_eq!(b.closed(1, 6 * MIN), 0);
}

/// Keys of one account read in one round, in any order, with a top-up between them: the round
/// keeps the lower balance and the next round sees the top-up against it (Codex review, pass 2:
/// replacing the round's read with the higher one hid the top-up for good).
#[test]
fn a_top_up_inside_a_round_reopens_the_account_at_the_next_round() {
    for order in [[0u8, 1], [1, 0]] {
        let mut b = Balances::new();
        b.read(key(0), 1, 4 * USD, 0);
        b.read(key(1), 1, 4 * USD, 0);
        let seen = |k: u8| if k == 0 { 3 * USD } else { 4 * USD };
        for k in order {
            b.read(key(k), 1, seen(k), 2 * MIN);
        }
        assert_eq!(b.runway(key(1), 2 * MIN), Some(6 * 60), "{order:?}: the lower read counts");
        assert_eq!(b.closed(2, 2 * MIN), 0b11);
        b.read(key(0), 1, 4 * USD, 4 * MIN);
        b.read(key(1), 1, 4 * USD, 4 * MIN);
        assert_eq!(b.closed(2, 4 * MIN), 0, "{order:?}: the top-up reopens it");
    }
}

/// A round's answers above and below the last round, in either order: the round is judged as its
/// lowest answer against the history before it, so a higher answer first cannot clear that
/// history as a top-up (Codex review, multimodel pass 1).
#[test]
fn a_round_with_a_higher_and_a_lower_answer_judges_the_lower_against_the_history() {
    for order in [[0u8, 1], [1, 0]] {
        let mut b = Balances::new();
        b.read(key(0), 1, 4 * USD, 0);
        b.read(key(1), 1, 4 * USD, 0);
        let seen = |k: u8| if k == 0 { 5 * USD } else { 3 * USD };
        for k in order {
            b.read(key(k), 1, seen(k), 2 * MIN);
        }
        assert_eq!(b.runway(key(0), 2 * MIN), Some(6 * 60), "{order:?}: $1 in 2 minutes, $3 left");
        assert_eq!(b.closed(2, 2 * MIN), 0b11, "{order:?}");
    }
}

/// A 402 before a key's first answer gives the key an account of its own; an answer from an
/// older poll then names the real account and must not reopen it (Codex review, multimodel pass 1).
#[test]
fn a_402_before_the_first_answer_moves_to_the_named_account() {
    let mut b = Balances::new();
    b.unpaid(key(0), 5 * MIN);
    b.read(key(0), 100, 9 * USD, 4 * MIN);
    assert_eq!((b.runway(key(0), 5 * MIN), b.closed(1, 5 * MIN)), (Some(0), 0b1));
    // The next round started after the 402: money there is a top-up.
    b.read(key(0), 100, 9 * USD, 6 * MIN);
    assert_eq!(b.closed(1, 6 * MIN), 0);
}

/// The 402 moves along even when the late answer adds nothing to its round, and when the
/// named account takes the slot of the key's own (all eight slots used) (Codex review,
/// multimodel pass 5).
#[test]
fn a_402_moves_along_on_a_redundant_answer_and_on_a_recycled_slot() {
    let mut b = Balances::new();
    b.read(key(1), 100, 9 * USD, 4 * MIN);
    b.unpaid(key(0), 5 * MIN);
    b.read(key(0), 100, 9 * USD, 4 * MIN);
    assert_eq!(b.closed(2, 5 * MIN), 0b11, "the redundant answer still carries the 402");

    let mut b = Balances::new();
    for k in 1..8u8 {
        b.read(key(k), 10 + u64::from(k), 9 * USD, 4 * MIN);
    }
    b.unpaid(key(0), 5 * MIN);
    b.read(key(0), 100, 9 * USD, 4 * MIN);
    assert_eq!(b.closed(1, 5 * MIN), 0b1, "the recycled slot keeps the 402");
}

/// A 402 in the same millisecond as the poll that names the account moves along too (Codex
/// review, multimodel pass 6).
#[test]
fn a_402_at_the_answers_own_time_moves_along() {
    let mut b = Balances::new();
    b.unpaid(key(0), 5 * MIN);
    b.read(key(0), 100, 9 * USD, 5 * MIN);
    assert_eq!((b.runway(key(0), 5 * MIN), b.closed(1, 5 * MIN)), (Some(0), 0b1));
}
