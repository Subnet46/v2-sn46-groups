# sn46-groups

Inside the miner proxy: which of a miner's keys for one provider share a limit (a group), how much
each group can carry (its capacity), and which key takes the next request. Pure: the time is an
argument, so every rule is deterministic and fuzzable.

- `Pool`: up to `KEYS_MAX` (8) keys of one provider. Each key starts as its own group at the
  provider's starting capacity. `Pool::choose` picks a key (`Choice`), `Pool::done` takes the
  provider's answer (`Outcome`) and says what was learned, `Pool::groups` reports each group.
- A group grows by one after `GROW_AFTER` successes in a row while full; a refusal (429) halves it
  and closes the key for Retry-After or a doubling backoff (2 s to 60 s).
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
