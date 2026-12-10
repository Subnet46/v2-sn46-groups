//! The rules of GRILL Q1, one test each.

use sn46_groups::{
    BACKOFF_MAX_MS, CUT_GAP_MS, Choice, DEAD_MS, GROW_HOLD_MS, KeyId, Learned, Outcome, Pool,
    PoolError, SLOW_CUT_AT, SLOW_WINDOW, Why, Wish,
};

fn key(index: u8) -> KeyId {
    KeyId::new(index).unwrap()
}

fn chosen(pool: &mut Pool, now: u64) -> KeyId {
    match pool.choose(now) {
        Choice::Key(id) => id,
        other => panic!("{other:?}"),
    }
}

/// A refusal of a call sent at the group's current generation.
fn refused(pool: &Pool, id: KeyId) -> Outcome {
    Outcome::Refused { retry_after_ms: None, sent: pool.generation(id) }
}

fn capacity(pool: &Pool) -> u32 {
    pool.groups(0)[0].capacity
}

/// Fills a one-key pool to `load` in flight.
fn fill(pool: &mut Pool, load: u32, now: u64) {
    while pool.groups(now)[0].in_flight < load {
        chosen(pool, now);
    }
}

#[test]
fn each_key_starts_as_its_own_group_and_a_full_group_is_busy() {
    let mut pool = Pool::new(2, 2, 512).unwrap();
    assert_eq!(pool.groups(0).len(), 2);
    let picks: Vec<u8> = (0..4).map(|_| chosen(&mut pool, 0).get()).collect();
    assert_eq!(picks, [0, 1, 0, 1], "fewest in flight first, then the lowest index");
    assert_eq!(pool.choose(0), Choice::Busy);
    pool.done(key(1), Outcome::Success, 1);
    assert_eq!(chosen(&mut pool, 1), key(1));
}

/// Keeps a one-key pool full and ends `n` calls fast at `now`.
fn full_successes(pool: &mut Pool, n: u32, now: u64) {
    for _ in 0..n {
        let cap = pool.groups(now)[0].capacity;
        fill(pool, cap, now);
        let _ = pool.on_time(key(0));
        pool.done(key(0), Outcome::Success, now);
    }
}

#[test]
fn a_full_group_grows_an_eighth_per_fast_success_up_to_the_maximum() {
    let mut pool = Pool::new(1, 64, 200).unwrap();
    full_successes(&mut pool, 1, 0);
    assert_eq!(capacity(&pool), 72, "one fast success while full adds an eighth");
    full_successes(&mut pool, 1, 0);
    assert_eq!(capacity(&pool), 81);
    full_successes(&mut pool, 20, 0);
    assert_eq!(capacity(&pool), 200, "never above the provider's maximum");
    let mut tiny = Pool::new(1, 1, 4).unwrap();
    full_successes(&mut tiny, 1, 0);
    assert_eq!(capacity(&tiny), 2, "at least one per success when small");
}

/// A call of a one-key pool, sent at generation `sent`, is late and then ends: what it taught.
fn late_call(pool: &mut Pool, sent: u32, now: u64) -> Option<Learned> {
    let told = pool.slow(key(0), sent, now);
    pool.done(key(0), Outcome::Slow { sent }, now).or(told)
}

/// Ends `n` calls of a one-key pool late, sent at the group's current generation.
fn late(pool: &mut Pool, n: u32, now: u64) -> Vec<Option<Learned>> {
    let sent = pool.generation(key(0));
    (0..n).map(|_| late_call(pool, sent, now)).collect()
}

#[test]
fn capacity_regrows_within_seconds_after_a_cut() {
    let mut pool = Pool::new(1, 200, 200).unwrap();
    fill(&mut pool, 160, 0);
    let cuts = late(&mut pool, SLOW_CUT_AT, 0);
    assert!(cuts[..4].iter().all(Option::is_none), "four late calls cut nothing");
    assert_eq!(capacity(&pool), 117, "the fifth: three quarters of the 156 it carried");
    full_successes(&mut pool, 100, GROW_HOLD_MS - 1);
    assert_eq!(capacity(&pool), 117, "no growth right after a cut");
    full_successes(&mut pool, 5, GROW_HOLD_MS);
    assert_eq!(capacity(&pool), 200, "five fast successes while full: back at the maximum");
}

#[test]
fn one_late_call_in_twenty_neither_cuts_nor_stops_growth() {
    // The prod re-test of 7 Dec: Engy answered about one long prompt in ten past the bound, and
    // each such call cut its key and held it from growing, so keys sat near 34 while one that
    // escaped the opening cuts carried 229 at the same latency.
    let mut pool = Pool::new(1, 32, 512).unwrap();
    for at in 0..200u64 {
        let now = at * CUT_GAP_MS;
        let cap = capacity(&pool);
        fill(&mut pool, cap, now);
        assert_eq!(late(&mut pool, 1, now), [None], "one late call is no queue");
        full_successes(&mut pool, SLOW_WINDOW - 1, now);
    }
    assert_eq!(capacity(&pool), 512);
}

#[test]
fn a_late_call_alone_cuts_nothing_while_its_call_runs() {
    let mut pool = Pool::new(1, 512, 512).unwrap();
    fill(&mut pool, 40, 0);
    let sent = pool.generation(key(0));
    assert_eq!(pool.slow(key(0), sent, 0), None);
    assert_eq!(capacity(&pool), 512);
}

#[test]
fn successes_below_capacity_teach_nothing() {
    let mut pool = Pool::new(1, 4, 512).unwrap();
    for _ in 0..64 {
        chosen(&mut pool, 0);
        pool.done(key(0), Outcome::Success, 0);
    }
    assert_eq!(capacity(&pool), 4);
}

#[test]
fn slow_successes_do_not_grow_capacity() {
    let mut pool = Pool::new(1, 8, 512).unwrap();
    for at in 0..100u64 {
        fill(&mut pool, 8, at * CUT_GAP_MS);
        let stale = Outcome::Slow { sent: pool.generation(key(0)).wrapping_sub(1) };
        pool.done(key(0), stale, at * CUT_GAP_MS);
    }
    assert_eq!(capacity(&pool), 8, "late first tokens never count as room");
}

#[test]
fn a_provider_queueing_a_quarter_of_its_calls_does_not_grow_on_the_fast_ones() {
    // It answers some calls fast and queues the rest: the late ones, though sent before the last
    // cut (stale, so they cut nothing), keep the group from growing on the fast ones.
    let mut pool = Pool::new(1, 16, 512).unwrap();
    fill(&mut pool, 16, 0);
    let stale = pool.generation(key(0)).wrapping_sub(1);
    for at in (GROW_HOLD_MS..GROW_HOLD_MS * 6).step_by(1_000) {
        for _ in 0..SLOW_CUT_AT {
            late_call(&mut pool, stale, at);
        }
        fill(&mut pool, 16, at);
        full_successes(&mut pool, SLOW_WINDOW - SLOW_CUT_AT, at);
    }
    assert_eq!(capacity(&pool), 16, "no growth while calls still come back late");
    full_successes(&mut pool, 8, GROW_HOLD_MS * 6 + GROW_HOLD_MS);
    assert!(capacity(&pool) > 16, "quiet for the hold: it grows again");
}

#[test]
fn a_burst_of_refusals_cuts_once() {
    let mut pool = Pool::new(1, 512, 512).unwrap();
    fill(&mut pool, 300, 0);
    let sent = pool.generation(key(0));
    let mut cuts = 0;
    for at in 0..200u64 {
        let outcome = Outcome::Refused { retry_after_ms: Some(1), sent };
        cuts += usize::from(pool.done(key(0), outcome, at * 50).is_some());
    }
    assert_eq!(cuts, 1, "calls sent before the cut are no evidence against it");
    assert_eq!(capacity(&pool), 225, "three quarters of the 300 it carried");
}

#[test]
fn late_calls_at_a_quarter_cut_by_at_most_half_without_ending_the_call() {
    let mut pool = Pool::new(1, 512, 512).unwrap();
    fill(&mut pool, 40, 0);
    let stale = pool.generation(key(0)).wrapping_sub(1);
    for _ in 0..SLOW_CUT_AT - 1 {
        assert_eq!(late_call(&mut pool, stale, 0), None);
    }
    let sent = pool.generation(key(0));
    let learned = pool.slow(key(0), sent, 0);
    let Some(Learned::Capacity { before, after, in_flight, why, .. }) = learned else {
        panic!("{learned:?}")
    };
    assert_eq!((before, after, in_flight, why), (512, 256, 36, Why::Slow), "half, not 27");
    assert_eq!(pool.groups(0)[0].in_flight, 36, "the call is still running");
    assert_eq!(pool.done(key(0), Outcome::Slow { sent }, 5_000), None, "one cut per call");
    // A call sent after the cut that is slow again cuts again, a second later.
    let again = pool.generation(key(0));
    assert_eq!(pool.slow(key(0), again, 500), None, "not twice within a second");
    assert_eq!(capacity(&pool), 256);
    assert!(pool.slow(key(0), again, CUT_GAP_MS).is_some());
    assert_eq!(capacity(&pool), 128);
}

#[test]
fn a_refusal_cuts_never_below_one_and_closes_the_key_with_backoff() {
    let mut pool = Pool::new(1, 5, 512).unwrap();
    chosen(&mut pool, 0);
    let first = refused(&pool, key(0));
    pool.done(key(0), first, 0);
    assert_eq!(capacity(&pool), 1, "three quarters of one call, never below one");
    assert_eq!(pool.choose(1_999), Choice::Busy, "closed for 2 s");
    let mut now = 2_000;
    let mut waits = Vec::new();
    for _ in 0..7 {
        chosen(&mut pool, now);
        let outcome = refused(&pool, key(0));
        pool.done(key(0), outcome, now);
        let reopens = pool.groups(now)[0].closed_until_ms;
        waits.push(reopens - now);
        now = reopens;
    }
    assert_eq!(waits, [4_000, 8_000, 16_000, 32_000, 60_000, 60_000, 60_000]);
    assert_eq!(pool.groups(now)[0].capacity, 1, "never below one");
    chosen(&mut pool, now);
    pool.done(key(0), Outcome::Success, now);
    chosen(&mut pool, now);
    let outcome = refused(&pool, key(0));
    pool.done(key(0), outcome, now);
    assert_eq!(pool.groups(now)[0].closed_until_ms - now, 2_000, "a success resets the backoff");
}

#[test]
fn a_retry_after_is_kept_up_to_a_minute() {
    let mut pool = Pool::new(1, 4, 512).unwrap();
    chosen(&mut pool, 0);
    pool.done(key(0), Outcome::Refused { retry_after_ms: Some(7_000), sent: 0 }, 0);
    assert_eq!(pool.groups(0)[0].closed_until_ms, 7_000);
    chosen(&mut pool, 7_000);
    pool.done(key(0), Outcome::Refused { retry_after_ms: Some(3_600_000), sent: 0 }, 7_000);
    assert_eq!(pool.groups(7_000)[0].closed_until_ms, 7_000 + BACKOFF_MAX_MS);
}

/// A refusal of a call sent before the group's last cut: it closes the key and is evidence for a
/// merge, but cuts nothing, so the merge rule is tested alone.
fn refused_stale(pool: &Pool, id: KeyId) -> Outcome {
    Outcome::Refused { retry_after_ms: None, sent: pool.generation(id).wrapping_sub(1) }
}

/// Both keys refused within `apart` ms of each other, while carrying `load` each.
fn correlated(pool: &mut Pool, at: u64, apart: u64, load: u32) -> Option<Learned> {
    for _ in 0..load {
        assert!(matches!(pool.choose(at), Choice::Key(_)));
    }
    let first = refused_stale(pool, key(0));
    assert_eq!(pool.done(key(0), first, at), None);
    let second = refused_stale(pool, key(1));
    pool.done(key(1), second, at + apart)
}

#[test]
fn two_keys_refused_together_three_times_merge_into_one_group() {
    let mut pool = Pool::new(2, 8, 512).unwrap();
    let mut learned = None;
    for round in 0..3u64 {
        let at = round * 120_000;
        learned = correlated(&mut pool, at, 500, 2);
        if round < 2 {
            assert_eq!(learned, None, "round {round}");
        }
    }
    let Some(Learned::Merged { kept, joined, capacity }) = learned else { panic!("{learned:?}") };
    assert_eq!((kept, joined), (key(0), key(1)));
    let groups = pool.groups(600_000);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].keys, 2);
    assert_eq!(capacity, groups[0].capacity, "the larger capacity, not the sum");
}

#[test]
fn refusals_further_apart_or_of_full_groups_never_merge() {
    let mut apart = Pool::new(2, 8, 512).unwrap();
    for round in 0..5u64 {
        assert_eq!(correlated(&mut apart, round * 120_000, 1_001, 2), None);
    }
    assert_eq!(apart.groups(1_000_000).len(), 2);
    // Each group at its capacity: refusals are explained by load, not by a shared limit.
    let mut full = Pool::new(2, 1, 1).unwrap();
    for round in 0..5u64 {
        assert_eq!(correlated(&mut full, round * 120_000, 100, 2), None);
    }
    assert_eq!(full.groups(1_000_000).len(), 2);
    // Three times, but spread over more than ten minutes.
    let mut slow = Pool::new(2, 8, 512).unwrap();
    for round in 0..3u64 {
        assert_eq!(correlated(&mut slow, round * 400_000, 100, 2), None);
    }
}

#[test]
fn a_dead_key_is_never_chosen_for_ten_minutes() {
    let mut pool = Pool::new(2, 4, 512).unwrap();
    assert_eq!(chosen(&mut pool, 0), key(0));
    pool.done(key(0), Outcome::Dead, 0);
    for now in [0, 1, DEAD_MS - 1] {
        let id = chosen(&mut pool, now);
        assert_eq!(id, key(1));
        pool.done(id, Outcome::Success, now);
    }
    assert_eq!(pool.groups(0)[0].keys_dead, 1);
    assert_eq!(chosen(&mut pool, DEAD_MS), key(0), "alive again");
}

#[test]
fn no_live_key_is_said_so() {
    let mut pool = Pool::new(1, 4, 512).unwrap();
    chosen(&mut pool, 0);
    pool.done(key(0), Outcome::Dead, 0);
    assert_eq!(pool.choose(1), Choice::NoLiveKey);
}

#[test]
fn among_equals_the_key_refused_longest_ago_goes_first() {
    let mut pool = Pool::new(3, 4, 512).unwrap();
    for (index, at) in [(0, 10_000), (1, 5_000)] {
        while chosen(&mut pool, at) != key(index) {}
        pool.done(key(index), Outcome::Refused { retry_after_ms: Some(1), sent: 0 }, at);
        for other in 0..3 {
            while pool.groups(at).iter().any(|g| g.first == key(other) && g.in_flight > 0) {
                pool.done(key(other), Outcome::Failed, at);
            }
        }
    }
    assert_eq!(chosen(&mut pool, 20_000), key(2), "never refused first");
    assert_eq!(chosen(&mut pool, 20_000), key(1), "then the one refused longest ago");
}

#[test]
fn a_pool_cannot_be_built_from_impossible_settings() {
    assert_eq!(Pool::new(0, 4, 512).unwrap_err(), PoolError::Keys);
    assert_eq!(Pool::new(9, 4, 512).unwrap_err(), PoolError::Keys);
    assert_eq!(Pool::new(1, 0, 512).unwrap_err(), PoolError::Capacity);
    assert_eq!(Pool::new(1, 600, 512).unwrap_err(), PoolError::Capacity);
    assert_eq!(Pool::new(1, 4, 5_000).unwrap_err(), PoolError::Capacity);
    assert!(KeyId::new(8).is_none());
}

#[test]
fn a_correlated_refusal_at_time_zero_counts_like_any_other() {
    // Found by the model fuzz: an empty record slot and a refusal at 0 ms looked alike, so the
    // refusal at 0 was overwritten and the third correlation never came.
    let mut pool = Pool::new(2, 8, 512).unwrap();
    let mut learned = None;
    for round in 0..3u64 {
        learned = correlated(&mut pool, round * 70_000, 0, 2);
    }
    assert!(matches!(learned, Some(Learned::Merged { .. })), "{learned:?}");
}

#[test]
fn a_shorter_retry_after_never_shortens_a_longer_cooldown() {
    // Codex gate pass 7: two calls in flight through one key, refused 60 s then 1 s.
    let mut pool = Pool::new(1, 4, 512).unwrap();
    chosen(&mut pool, 0);
    chosen(&mut pool, 0);
    pool.done(key(0), Outcome::Refused { retry_after_ms: Some(60_000), sent: 0 }, 0);
    pool.done(key(0), Outcome::Refused { retry_after_ms: Some(1_000), sent: 0 }, 10);
    assert_eq!(pool.groups(10)[0].closed_until_ms, 60_000);
    assert_eq!(pool.choose(30_000), Choice::Busy);
}

#[test]
fn late_calls_the_router_gave_up_on_still_count() {
    // Engy on 7 Dec: the router's first-token timer left queued calls, which end `Failed`.
    let mut pool = Pool::new(1, 512, 512).unwrap();
    fill(&mut pool, 100, 0);
    let sent = pool.generation(key(0));
    let mut cuts = Vec::new();
    for _ in 0..SLOW_CUT_AT {
        cuts.push(pool.slow(key(0), sent, 0));
        assert_eq!(pool.done(key(0), Outcome::Failed, 0), None);
    }
    assert!(cuts[..4].iter().all(Option::is_none));
    assert!(cuts[4].is_some(), "the fifth late call cuts, though none ended `Slow`");
    assert_eq!(capacity(&pool), 256);
}

#[test]
fn long_answers_still_streaming_count_as_on_time_from_their_first_token() {
    // Codex pass 1: 45 answers that started in time and still stream, and five queued calls.
    let mut pool = Pool::new(1, 512, 512).unwrap();
    fill(&mut pool, 50, 0);
    let sent = pool.generation(key(0));
    for _ in 0..SLOW_CUT_AT {
        for _ in 0..9 {
            let _ = pool.on_time(key(0));
        }
        assert_eq!(pool.slow(key(0), sent, 0), None, "a tenth late is no queue");
    }
    assert_eq!(capacity(&pool), 512);
}

#[test]
fn a_slow_cut_of_an_odd_capacity_keeps_the_larger_half() {
    let mut pool = Pool::new(1, 3, 512).unwrap();
    for at in 0..u64::from(SLOW_CUT_AT) {
        chosen(&mut pool, at * CUT_GAP_MS);
        late(&mut pool, 1, at * CUT_GAP_MS);
    }
    assert_eq!(capacity(&pool), 2, "half of 3, rounded up");
}

#[test]
fn a_call_found_late_after_its_first_token_is_counted_once() {
    // Codex pass 2: three calls in time and one counted on time then found late by the provider's
    // usage, over and over, are a quarter late: the late one replaces its on-time count.
    let mut pool = Pool::new(1, 512, 512).unwrap();
    fill(&mut pool, 100, 0);
    let sent = pool.generation(key(0));
    let mut cut = None;
    for _ in 0..SLOW_CUT_AT {
        for _ in 0..3 {
            pool.on_time(key(0));
        }
        let sample = pool.on_time(key(0));
        cut = cut.or(pool.late_after_all(key(0), sample, sent, 0));
    }
    assert!(cut.is_some(), "five late of the last twenty");
    assert_eq!(capacity(&pool), 256);
}

#[test]
fn a_late_finding_after_its_sample_left_the_window_changes_nothing() {
    // Codex pass 3: usage that comes after twenty newer first tokens must not mark a newer call.
    let mut pool = Pool::new(1, 512, 512).unwrap();
    fill(&mut pool, 100, 0);
    let sent = pool.generation(key(0));
    let old: Vec<u64> = (0..SLOW_CUT_AT).map(|_| pool.on_time(key(0))).collect();
    for _ in 0..SLOW_WINDOW - SLOW_CUT_AT {
        let _ = pool.on_time(key(0));
    }
    // Codex pass 4: even with the window at the cut share, an expired finding does nothing.
    let stale = sent.wrapping_sub(1);
    for _ in 0..SLOW_CUT_AT {
        assert_eq!(pool.slow(key(0), stale, 0), None);
    }
    for sample in old {
        assert_eq!(pool.late_after_all(key(0), sample, sent, 0), None);
    }
    assert_eq!(capacity(&pool), 512, "nothing cut for the expired findings");
}

/// Three keys merged into one group of capacity 8: all three refused together, round after round
/// (the first merge takes three, the second three more within the ten minutes).
/// Nothing is left in flight and every key is open again at [`AT`].
fn merged_three() -> Pool {
    let mut pool = Pool::new(3, 8, 512).unwrap();
    for round in 0..8u64 {
        if pool.groups(round * 60_000).len() == 1 {
            break;
        }
        let at = round * 60_000;
        let held: Vec<KeyId> = (0..3).map(|_| chosen(&mut pool, at)).collect();
        assert_eq!(held.iter().map(|id| id.get()).sum::<u8>(), 3, "one call on each key");
        for id in held {
            let outcome = refused_stale(&pool, id);
            let _ = pool.done(id, outcome, at + u64::from(id.get()) * 100);
        }
    }
    assert_eq!(pool.groups(AT).len(), 1, "one group of three keys");
    pool
}

const AT: u64 = 3_600_000;

fn wished(pool: &mut Pool, wish: Wish) -> KeyId {
    match pool.choose_for(AT, 0, wish) {
        Choice::Key(id) => id,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_conversation_takes_the_same_key_of_its_group_whatever_the_load() {
    let mut pool = merged_three();
    let wish = Wish { group: Some(key(0)), conversation: Some(0x5EED) };
    let home = wished(&mut pool, wish);
    for _ in 0..5 {
        assert_eq!(wished(&mut pool, wish), home, "six in flight on one key, none on the others");
    }
    // Without a conversation the call goes to the key with the fewest in flight, as before.
    assert_ne!(wished(&mut pool, Wish { group: Some(key(0)), conversation: None }), home);
}

#[test]
fn conversations_spread_over_the_keys_of_a_group() {
    let mut pool = merged_three();
    let mut seen = [0u32; 3];
    for conversation in 0..300u64 {
        let wish = Wish { group: Some(key(1)), conversation: Some(conversation * 0x9E37_79B9) };
        let id = wished(&mut pool, wish);
        seen[usize::from(id.get())] += 1;
        assert_eq!(pool.done(id, Outcome::Failed, AT), None);
    }
    assert!(seen.iter().all(|&n| n > 60), "{seen:?}");
}

#[test]
fn a_closed_key_moves_only_its_own_conversations() {
    let mut pool = merged_three();
    let homes: Vec<KeyId> = (0..200u64)
        .map(|c| {
            let id = wished(&mut pool, Wish { group: Some(key(0)), conversation: Some(c << 20) });
            assert_eq!(pool.done(id, Outcome::Failed, AT), None);
            id
        })
        .collect();
    // Key 2 is refused: closed for its back-off.
    let held = wished(&mut pool, Wish { group: Some(key(0)), conversation: Some(0) });
    assert_eq!(held, homes[0]);
    let closed = key(2);
    while wished(&mut pool, Wish::default()) != closed {}
    let outcome = refused_stale(&pool, closed);
    let _ = pool.done(closed, outcome, AT);
    for (c, home) in homes.iter().enumerate() {
        let wish = Wish { group: Some(key(0)), conversation: Some((c as u64) << 20) };
        let id = wished(&mut pool, wish);
        if *home == closed {
            assert_ne!(id, closed, "a closed key takes nothing");
        } else {
            assert_eq!(id, *home, "conversation {c} keeps its key");
        }
        assert_eq!(pool.done(id, Outcome::Failed, AT), None);
    }
}

#[test]
fn the_wished_group_is_taken_while_it_has_room_and_another_when_it_is_full() {
    let mut pool = Pool::new(3, 2, 512).unwrap();
    let wish = Wish { group: Some(key(2)), conversation: Some(7) };
    assert_eq!(pool.choose_for(0, 0, wish), Choice::Key(key(2)));
    assert_eq!(pool.choose_for(0, 0, wish), Choice::Key(key(2)), "not the idle keys 0 and 1");
    assert_eq!(pool.choose_for(0, 0, wish), Choice::Key(key(0)), "full: the least busy other");
    // A skipped key is never taken, wished or not; a wish for a key the pool lacks is no wish.
    let mut pool = Pool::new(3, 2, 512).unwrap();
    assert_eq!(pool.choose_for(0, 0b100, wish), Choice::Key(key(0)));
    let none = Wish { group: KeyId::new(7), conversation: Some(7) };
    assert_eq!(pool.choose_for(0, 0, none), Choice::Key(key(1)));
}
