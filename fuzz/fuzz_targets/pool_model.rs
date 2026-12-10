//! The pool against a reference written apart from it, on any sequence of choices, outcomes and time
//! steps. After every step: the same choice, the same groups (keys, dead keys, capacity, load, when
//! closed), and capacity between 1 and the provider's maximum. Also: a chosen key was open, alive and
//! had room in its group; merges happen only where the reference saw three correlated refusals.
//! Half the choices carry a wish (a group, with or without a conversation): the wished group's key
//! is taken while one of them can, the conversation's own among them.
#![no_main]
use libfuzzer_sys::fuzz_target;
use sn46_groups::{Choice, GroupView, KeyId, Learned, Outcome, Pool, Why, Wish};

#[derive(Clone, Copy, Default)]
struct K {
    group: usize,
    in_flight: u32,
    closed_until: u64,
    backoff: u64,
    refused_at: Option<u64>,
    snap: (u32, u32),
    dead_until: u64,
}

struct Model {
    keys: Vec<K>,
    cap: [u32; 8],
    /// Each group's last calls, oldest first: true for a late first token.
    late: [Vec<bool>; 8],
    /// Calls counted per group: the next sample number.
    seen: [u64; 8],
    generation: [u32; 8],
    last_cut: [Option<u64>; 8],
    congested: [Option<u64>; 8],
    max: u32,
    pairs: Vec<Vec<u64>>,
}

impl Model {
    fn load(&self, g: usize) -> u32 {
        self.keys.iter().filter(|k| k.group == g).map(|k| k.in_flight).sum()
    }
    /// How far a conversation hashes from key `i` (SplitMix64's finaliser over the pair).
    fn away(conversation: u64, i: usize) -> u64 {
        let mut z = conversation ^ (i as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn choose(&mut self, now: u64, wish: Wish) -> Choice {
        if self.keys.iter().all(|k| k.dead_until > now) {
            return Choice::NoLiveKey;
        }
        let eligible = (0..self.keys.len()).filter(|&i| {
            let k = self.keys[i];
            k.dead_until <= now && k.closed_until <= now && self.load(k.group) < self.cap[k.group]
        });
        let wished = wish
            .group
            .map(|id| usize::from(id.get()))
            .filter(|&i| i < self.keys.len())
            .map(|i| self.keys[i].group);
        let rank = |i: usize| {
            let k = self.keys[i];
            let inside = wished == Some(k.group);
            let away = wish.conversation.filter(|_| inside).map_or(0, |c| Self::away(c, i));
            (!inside, away, k.in_flight, k.refused_at, i)
        };
        let Some(i) = eligible.min_by_key(|&i| rank(i)) else {
            return Choice::Busy;
        };
        self.keys[i].in_flight += 1;
        Choice::Key(KeyId::new(i as u8).unwrap())
    }
    fn cut(&mut self, g: usize, sent: u32, why: Why, now: u64) -> Option<Learned> {
        self.congested[g] = Some(self.congested[g].map_or(now, |at| at.max(now)));
        if sent != self.generation[g] || self.last_cut[g].is_some_and(|at| now - at < 1_000) {
            return None;
        }
        let (before, load) = (self.cap[g], self.load(g));
        let floor = if why == Why::Slow { before.div_ceil(2) } else { 0 };
        let after = (before.min(load) * 3 / 4).max(floor).max(1).min(before);
        self.generation[g] = self.generation[g].wrapping_add(1);
        self.last_cut[g] = Some(now);
        self.cap[g] = after;
        let group = KeyId::new(g as u8).unwrap();
        (after < before).then_some(Learned::Capacity { group, before, after, in_flight: load, why })
    }
    fn record(&mut self, g: usize, late: bool) {
        self.seen[g] += 1;
        self.late[g].push(late);
        if self.late[g].len() > 20 {
            self.late[g].remove(0);
        }
    }
    /// A slow cut once five of the last twenty calls were late.
    fn slow_cut(&mut self, g: usize, sent: u32, now: u64) -> Option<Learned> {
        if self.late[g].iter().filter(|&&l| l).count() < 5 {
            return None;
        }
        self.cut(g, sent, Why::Slow, now)
    }
    fn done(&mut self, i: usize, outcome: Outcome, now: u64) -> Option<Learned> {
        let g = self.keys[i].group;
        let mut learned = None;
        match outcome {
            Outcome::Success => {
                self.keys[i].backoff = 0;
                let held = self.congested[g].is_some_and(|at| now.saturating_sub(at) < 10_000);
                if self.load(g) >= self.cap[g] && !held && self.cap[g] < self.max {
                    let before = self.cap[g];
                    self.cap[g] = (before + (before / 8).max(1)).min(self.max);
                    let group = KeyId::new(g as u8).unwrap();
                    let in_flight = self.load(g);
                    let (after, why) = (self.cap[g], Why::Grew);
                    learned = Some(Learned::Capacity { group, before, after, in_flight, why });
                }
            }
            Outcome::Slow { sent } => {
                self.keys[i].backoff = 0;
                learned = self.slow_cut(g, sent, now);
            }
            Outcome::Refused { retry_after_ms, sent } => {
                let snap = (self.load(g), self.cap[g]);
                let cut = self.cut(g, sent, Why::Refused, now);
                let k = &mut self.keys[i];
                let backoff = k.backoff.clamp(2_000, 60_000);
                k.closed_until = k.closed_until.max(now + retry_after_ms.map_or(backoff, |r| r.min(60_000)));
                k.backoff = (backoff * 2).min(60_000);
                k.refused_at = Some(now);
                k.snap = snap;
                learned = self.correlate(i, now).or(cut);
            }
            Outcome::Dead => self.keys[i].dead_until = now + 600_000,
            Outcome::Failed => {}
        }
        self.keys[i].in_flight -= 1;
        learned
    }
    fn correlate(&mut self, i: usize, now: u64) -> Option<Learned> {
        for o in 0..self.keys.len() {
            let (me, them) = (self.keys[i], self.keys[o]);
            let Some(at) = them.refused_at else { continue };
            if them.group == me.group || now.abs_diff(at) > 1_000 || me.snap.0 + them.snap.0 >= me.snap.1 + them.snap.1 {
                continue;
            }
            let pair = i.min(o) * 8 + i.max(o);
            let times = &mut self.pairs[pair];
            if times.len() == 3 {
                let oldest = (0..3).min_by_key(|&s| times[s]).unwrap();
                times.remove(oldest);
            }
            times.push(now);
            if times.iter().filter(|&&t| now - t <= 600_000).count() >= 3 {
                let (kept, joined) = (me.group.min(them.group), me.group.max(them.group));
                let capacity = self.cap[kept].max(self.cap[joined]);
                self.keys.iter_mut().filter(|k| k.group == joined).for_each(|k| k.group = kept);
                self.cap[kept] = capacity;
                self.seen[kept] = self.seen[kept].max(self.seen[joined]) + 20;
                self.late[kept].clear();
                self.late[joined].clear();
                self.generation[kept] = self.generation[kept].max(self.generation[joined]).wrapping_add(1);
                self.last_cut[kept] = self.last_cut[kept].max(self.last_cut[joined]);
                self.congested[kept] = self.congested[kept].max(self.congested[joined]);
                self.pairs.iter_mut().for_each(Vec::clear);
                let id = |g: usize| KeyId::new(g as u8).unwrap();
                return Some(Learned::Merged { kept: id(kept), joined: id(joined), capacity });
            }
        }
        None
    }
    fn groups(&self, now: u64) -> Vec<GroupView> {
        (0..self.keys.len())
            .filter(|&i| self.keys[i].group == i)
            .map(|g| {
                let members: Vec<K> = self.keys.iter().copied().filter(|k| k.group == g).collect();
                let live: Vec<K> = members.iter().copied().filter(|k| k.dead_until <= now).collect();
                let open = live.iter().any(|k| k.closed_until <= now);
                GroupView {
                    first: KeyId::new(g as u8).unwrap(),
                    keys: members.len() as u8,
                    keys_dead: (members.len() - live.len()) as u8,
                    capacity: self.cap[g],
                    in_flight: self.load(g),
                    closed_until_ms: if open { 0 } else { live.iter().map(|k| k.closed_until).min().unwrap_or(0) },
                    members: (0..self.keys.len())
                        .filter(|&i| self.keys[i].group == g && self.keys[i].dead_until <= now)
                        .fold(0u8, |m, i| m | 1 << i),
                }
            })
            .collect()
    }
}

fuzz_target!(|data: &[u8]| {
    let [keys, start, max, ops @ ..] = data else { return };
    let keys = usize::from(keys % 8) + 1;
    let max = u32::from(*max % 64) + 1;
    let start = u32::from(*start) % max + 1;
    let mut pool = Pool::new(keys, start, max).unwrap();
    let mut model = Model {
        keys: (0..keys).map(|i| K { group: i, ..K::default() }).collect(),
        cap: [start; 8],
        late: Default::default(),
        seen: [0; 8],
        generation: [0; 8],
        last_cut: [None; 8],
        congested: [None; 8],
        max,
        pairs: vec![Vec::new(); 64],
    };
    // Each call in flight with the generation its group had when it was chosen, and its sample
    // number once counted on time.
    let mut outstanding: Vec<(KeyId, u32, Option<u64>)> = Vec::new();
    let mut now: u64 = 0;
    for op in ops.chunks(2) {
        let (kind, arg) = (op[0], op.get(1).copied().unwrap_or(0));
        match kind % 4 {
            0 | 1 => {
                // Every second choice wishes for a group (maybe one the pool lacks), and half of
                // those for one of sixteen conversations.
                let wish = if kind % 4 == 1 {
                    let conversation = (arg & 8 != 0).then_some(u64::from(arg >> 4));
                    Wish { group: KeyId::new(arg & 7), conversation }
                } else {
                    Wish::default()
                };
                let got = pool.choose_for(now, 0, wish);
                assert_eq!(got, model.choose(now, wish));
                if let Choice::Key(id) = got {
                    outstanding.push((id, pool.generation(id), None));
                }
            }
            2 if !outstanding.is_empty() && kind & 0xE0 == 0x60 => {
                let at = usize::from(arg) % outstanding.len();
                let (id, sent, sample) = outstanding[at];
                let Some(sample) = sample else { continue };
                let g = model.keys[usize::from(id.get())].group;
                let age = model.seen[g].checked_sub(sample + 1).filter(|age| *age < 20);
                let len = model.late[g].len() as u64;
                let expected = match age.filter(|age| *age < len) {
                    Some(age) => {
                        model.late[g][(len - 1 - age) as usize] = true;
                        model.slow_cut(g, sent, now)
                    }
                    None => None,
                };
                assert_eq!(pool.late_after_all(id, sample, sent, now), expected);
            }
            2 if !outstanding.is_empty() && kind & 0xC0 == 0x40 => {
                let at = usize::from(arg) % outstanding.len();
                let id = outstanding[at].0;
                let g = model.keys[usize::from(id.get())].group;
                let expected = model.seen[g];
                model.record(g, false);
                let sample = pool.on_time(id);
                assert_eq!(sample, expected);
                outstanding[at].2 = Some(sample);
            }
            2 if !outstanding.is_empty() && kind & 0x80 != 0 => {
                let (id, sent, _) = outstanding[usize::from(arg) % outstanding.len()];
                let g = model.keys[usize::from(id.get())].group;
                model.record(g, true);
                assert_eq!(pool.slow(id, sent, now), model.slow_cut(g, sent, now));
            }
            2 if !outstanding.is_empty() => {
                let (id, sent, _) = outstanding.swap_remove(usize::from(arg) % outstanding.len());
                let outcome = match (kind >> 2) % 7 {
                    0 | 1 => Outcome::Success,
                    2 => Outcome::Refused { retry_after_ms: None, sent },
                    3 => Outcome::Refused { retry_after_ms: Some(u64::from(arg) * 500), sent },
                    4 => Outcome::Dead,
                    5 => Outcome::Slow { sent },
                    _ => Outcome::Failed,
                };
                assert_eq!(pool.done(id, outcome, now), model.done(usize::from(id.get()), outcome, now));
            }
            _ => now += u64::from(arg) * u64::from(kind >> 2) * 37,
        }
        let groups = pool.groups(now);
        assert_eq!(groups, model.groups(now));
        for g in &groups {
            assert!((1..=max).contains(&g.capacity));
        }
        let held: u32 = groups.iter().map(|g| g.in_flight).sum();
        assert_eq!(held as usize, outstanding.len());
    }
});
