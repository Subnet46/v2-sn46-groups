# sn46-groups

Inside the miner proxy: which of a miner's keys for one provider share a limit (a group), how much
each group can carry (its capacity), and which key takes the next request. Pure: the time is an
argument, so every rule is deterministic and fuzzable.

- `Pool`: up to `KEYS_MAX` (8) keys of one provider. Each key starts as its own group at the
  provider's starting capacity. `Pool::choose` picks a key (`Choice`), `Pool::done` takes the
  provider's answer (`Outcome`) and says what was learned, `Pool::groups` reports each group.
- Congestion (a 429, or late first tokens on `SLOW_CUT_AT` of the group's last `SLOW_WINDOW` calls:
  `Outcome::Slow`, `Pool::slow`) cuts a group to three quarters of what it carries, a slow cut never
  below half its capacity, once per overload: only a call sent since the last cut (its
  `Pool::generation`) and at most once a second. One late call alone cuts nothing. A call is
  counted as its first token comes: `Pool::on_time` or `Pool::slow`. A 429 also
  closes the key for Retry-After or a doubling backoff (2 s to 60 s).
- `GROW_HOLD_MS` after its last congestion signal (a stale one too), each fast success of a full
  group grows it by an eighth, up to the provider's maximum.
- Two groups merge when their keys are refused together `MERGE_AFTER` times within ten minutes:
  they share one account's limit. Groups never split within a boot.
- A key refused as unauthorised or unpaid (401, 402, 403) is dead for ten minutes.

## Build and test

```sh
cargo test
cargo +nightly fuzz run pool_model
```

Full house checks: `scripts/check-rust-quality.py --root <this clone>` from the v2 workspace.

Used by `sn46-miner-proxy`; the starting and maximum capacities come from `v2-sn46-providers`.
Decisions: ADR 0002 (keys stay in the miner's enclave), 0008 (routing).
