# ADR — Topology-aware local inference admission

- Status: PROPOSED (non-normative research)
- Date: 2026-11-25
- Tracking issue: https://github.com/prometheosai/prometheos-lite/issues/360
- Historical observed baseline: `b9553f3f21bb79cc7e73b0b5c54390e8d649398d`
- Reconciliation baseline: `a2bf5e44907c7947d07483ed99842cdd9bf01848`

## Context and shared findings

Apple Silicon UMA allows processors to access shared physical memory. MLX exposes common arrays with processor-specific execution and lazy evaluation; shared buffers can avoid some copies, not synchronization or all temporary allocations. Metal's recommended working-set size is guidance, not total GPU-exclusive capacity. CUDA Unified Memory provides managed address/access semantics; on discrete devices physical RAM and VRAM remain separate and migration/remote access has cost, especially with platform-specific restrictions. Windows shared GPU memory is not local GDDR. Capacity determines possible fit; bandwidth, latency and compute determine performance. SSD spill is not equivalent to VRAM. A shared immutable model can reduce duplicated weight allocations, but KV, scratch, authorization, isolation and concurrency still matter.

```text
Declared work + effective authority
              |
     compatible resource plan
              |
   physical pool + device topology
              |
    backend execution + observation
              |
    attributable evidence / release
```

Adopt the abstraction, not the silicon or vendor-specific implementation. Keep logical interfaces stable while physical constraints remain explicit. Existing backend APIs and supported placement strategies take precedence over theoretical designs.

## Evidence status and constraints

PROPOSED / NOT RUN (non-normative research). Original research execution: no runtime, code, schema, dependency, infrastructure or governance change is authorized by this ADR, and none was executed; no local benchmark, hardware experiment, inference qualification or implementation was run. The worked numbers below are synthetic documentary examples, not measurements. Subsequent documentary review of this ADR is review of a document only: it does not constitute, and does not upgrade to, hardware qualification, implementation evidence or benchmark evidence. No claims about actual hardware capacity, throughput or project implementation. No paid infrastructure, cloud fallback without policy approval, deployment, self-approval, direct main push, automatic merge, or bypass of any existing security hold or dependency gate. Source documentation is conceptual evidence, not benchmark evidence. Exact backend revisions and rights/licensing must be qualified before adoption; no external source code copied. This ADR references tracking issue #360 without closing or resolving it, and retains the historical observed and reconciliation baselines recorded in the header.

## Source references (reviewed 2026-11-25)

- Apple Metal: https://developer.apple.com/documentation/metal/mtldevice/recommendedmaxworkingsetsize
- Apple Metal storage modes: https://developer.apple.com/documentation/metal/setting-resource-storage-modes
- MLX unified memory: https://ml-explore.github.io/mlx/build/html/usage/unified_memory.html
- NVIDIA CUDA Unified Memory: https://docs.nvidia.com/cuda/cuda-programming-guide/04-special-topics/unified-memory.html
- llama.cpp multi-GPU: https://github.com/ggml-org/llama.cpp/blob/master/docs/multi-gpu.md
- vLLM prefix caching (candidate reference; version qualification required): https://docs.vllm.ai/en/latest/features/automatic_prefix_caching.html

## Coordinated records (distinct owners)

- prometheosai/prometheos-lite: https://github.com/prometheosai/prometheos-lite/issues/360
- prometheosai/foundry: https://github.com/prometheosai/foundry/issues/232
- prometheosai/soma: https://github.com/prometheosai/soma/issues/221
- diegorhoger/HIVE: https://github.com/diegorhoger/HIVE/issues/12
- prometheosai/OS: https://github.com/prometheosai/OS/issues/120
- diegorhoger/graphengine: https://github.com/diegorhoger/graphengine/issues/147
- diegorhoger/engineering-os: https://github.com/diegorhoger/engineering-os/issues/75
- diegorhoger/orbit: https://github.com/diegorhoger/orbit/issues/52
- diegorhoger/Atlas: https://github.com/diegorhoger/Atlas/issues/41
- diegorhoger/.agents: https://github.com/diegorhoger/.agents/issues/8

## Proposed project-specific decision

Lite owns governed execution, model/provider/harness adapters and authoritative work state. This is an experimental inference-control-plane proposal, not a stable alpha promise or permission to implement a tensor engine. Extend #133 (routing) and #137 (pressure/recovery). Use the existing adapter/service boundary; external engines own tensor allocation and actual placement.

Proposed flow: discover topology and backend versions → estimate per-pool demand → validate effective policy and freshness → reserve atomically → request a backend-supported placement → observe actual execution → release/reconcile → issue a receipt. Expose requested vs granted resources, device and pool IDs, checkpoint/quantization/context, reservation generation, observed residency, peak allocations, transfer bytes if available, fallback reason, cancellation and release. Retain unmeasured fields as UNKNOWN. Do not promise a placement a backend cannot expose.

For each pool, check active allocations + reservations + new request + reserve against usable capacity. Avoid double-counting shared physical storage. Estimate model bytes as parameter count × bits / 8 plus metadata and actual allocation overhead; KV for standard full attention is approximately 2 × layers × KV heads × head dimension × cached tokens × element bytes per sequence; handle different attention architectures explicitly. Include scratch, fragmentation, concurrent sessions, OS/display use and headroom. For MoE distinguish total resident weights and active experts; measure offload and transfer cost.

Compare CPU-only, single-GPU, layer split across unequal GPUs, separate workers, and UMA Metal/MLX where supported. No silent context/precision/quality decrease, cloud fallback, or device migration. The runtime must reject or offer a policy-authorized alternative. Do not treat the proposed resource fabric as a new project.

## Resource accounting and atomic admission (proposed, NOT_RUN)

This section refines the per-pool sentence above. It is a documentary model only; no code, GPU, model or hardware experiment was executed.

### Terms

| Term | Meaning |
|---|---|
| Usable capacity `U_b` | Versioned capacity of physical backing `b`, after platform/OS/display reserve. Not total marketed memory. |
| Active allocation `A_b` | Bytes of converted allocations backed by `b`, summed over **distinct physical allocations**. Each allocation is identified by its allocation id: several pool views or mappings of one allocation are aliases and count once, while two distinct allocations that share one backing id both count. |
| Unconverted reservation `R_b` | Bytes held by a reservation that has not converted to an allocation. |
| New request `N_b` | Bytes requested by this admission. |
| Required reserve `H_b` | Policy headroom that is never available to requests. |
| Shared backing `S` | One physical allocation mapped into several pool views (e.g. shared immutable weights). One allocation debit, many views; views are aliases, not additional allocations. |
| Pool working set `W_p` | Address-space / working-set limit of pool `p`, if the backend exposes a distinct limit. |

### Backing constraint (capacity, counted once)

For every backing `b`:

```text
A_b + R_b + N_b + H_b <= U_b
```

`A_b` counts each **distinct physical allocation** once, even when the same allocation is visible in several pools; pool views and other aliases of one allocation never add a second backing debit. A shared backing id alone does not make allocations aliases: distinct allocations backed by the same physical pool are each counted in full, because they consume that pool's capacity independently. Deduplicate by allocation identity and alias relation, not by backing id.

### Pool constraint (working set)

For every pool `p`:

```text
V_p + Q_p + M_p + G_p <= W_p
```

`V_p` is the sum of pool views (shared allocations included once per pool view), `Q_p` unconverted reservations scoped to `p`, `M_p` the new request's pool bytes, `G_p` the pool guard. This constraint is checked only when `W_p` is genuinely distinct from `U_b`; it must not be used to double-count shared physical capacity.

### Conversion invariant (no double counting)

Each reservation `r` is counted in exactly one of `R` or `A`:

```text
convert(r):  R -= r.bytes ; A += r.bytes ; r.state = CONVERTED
```

A conversion that increments `A` without decrementing `R` causes false refusal; one that clears `R` without incrementing `A` causes false admission. The invariant `A + R` is unchanged by conversion.

### Atomic multi-pool admission

1. Begin one transaction, acquire the inventory lock (row lock, or an isolation level that serializes conflicting writers), and read the current inventory generation `g` inside it. A snapshot taken before the transaction, or an unlocked read, is insufficient.
2. Build the request over all required pools `P` and backings `B`.
3. Add `N` to tentative totals.
4. Check every backing and every required pool constraint with checked arithmetic.
5. Commit only through an atomic conditional generation comparison in the same transaction that writes the reservations (compare-and-swap on `generation = g`, e.g. a conditional update, or equivalent serializable/locked isolation). A separate generation read immediately before an unconditional commit is insufficient: a concurrent admission could advance the generation between that read and the write.
6. If any constraint fails or the conditional generation comparison does not match, admit nothing: no ledger mutation, complete rollback.
7. Otherwise write all reservation rows in the same transaction with generation `g` and expiry. Either every required pool commits or none does.
8. Conversion re-reads generation inside its own transaction, compares atomically under the same conditional requirement, and moves `R` to `A`.
9. Any post-write validation failure rolls back the complete transaction.

Concurrent generation changes therefore serialize with admission or cause refusal with complete rollback: a competing transaction that commits first makes this one's conditional comparison fail (no rows written), while one that commits later observes this transaction's rows and generation. The lock/isolation choice and the conditional write together must guarantee that no reservation is written against a generation it did not validate.

### Lifecycle and refusal rules

- States: `RESERVED -> CONVERTED | RELEASED | EXPIRED | CANCELLED`.
- Stale generation: a reservation observed at generation `g` cannot convert or release against generation `g' != g`; reconcile instead.
- Expiry is conservative: an expired reservation stays counted until an explicit reconcile transaction marks it `EXPIRED`; capacity is not reused by id alone.
- Cancellation before conversion releases `R`; cancellation after conversion does not free `A` until the effect is retired.
- Converted allocation capacity is released only after verified retirement. A lease expiry or a cancellation request alone never reclaims capacity: it changes intent, not verified state.
- Release is idempotent in the resource ledger by reservation/allocation id plus generation, and only after verified retirement. Ledger idempotency is a bookkeeping invariant for capacity accounting; it does not prove that backend execution or external effects happened exactly once. Exactly-once effects, if claimed, require the effect owner's own evidence - the ledger can only prevent double-debiting capacity.
- Overflow: checked add/sub; any overflow refuses admission, never wraps.
- Duplicate backing: inventory entries with distinct pool ids but one backing id are collapsed for capacity; their capacities are not added. This deduplicates capacity only, not distinct allocations: `A_b` still counts every distinct allocation on that backing.
- Reconciliation: on observed-vs-ledger mismatch, emit a receipt and block new admission until resolved; never silently inflate or deflate.

### Atomicity negative controls (PROPOSED, NOT_RUN)

- Concurrent inventory change: generation advances between the in-transaction read and commit -> the conditional commit fails, the transaction refuses and writes no rows.
- Read-then-unconditional-write: a plain generation read immediately before an unconditional reservation write is the negative control; the design must not rely on it, because a concurrent admission can interleave between that read and the write.
- Two competing reservation requests: both observe enough capacity, but their sum does not fit -> exactly one commits; the other receives a typed refusal. They must never both commit.
- Partial multi-pool commit: one required pool fails -> no reservation row survives in any pool.

### Worked synthetic examples (PROPOSED, NOT_RUN)

All numbers are bytes. None is benchmark or hardware evidence.

1. Single pool, admit: `U=1000, H=100, A=300, R=100, N=400` -> `900 <= 1000` ADMIT. After reservation `R=500`; after conversion `A=700, R=100`.
2. Single pool, refuse: `U=1000, H=100, A=400, R=200, N=400` -> `1100 > 1000` REFUSE; ledger unchanged.
3. Conversion: before `A=300, R=200`; correct conversion -> `A=500, R=0`. Double-counting negative control: `A=500, R=200` (allocation added but reservation not retired) must be unreachable. Lost-reservation negative control: `A=300, R=0` must be unreachable.
4. Shared backing: unique backing use `200 shared + 200 private + 300 private = 700`; with `H=100, N=200` -> `1000 <= 1000` ADMIT. Summing pool views (`400 + 500 + 200 + 100 = 1200`) would falsely refuse; that is the negative control. Separate pool check: `W=800, V=500, M=200, G=50` -> `750 <= 800` ADMIT.
5. Atomic rollback: pool 1 `U=500, H=50, A=300, N=200` -> `550 > 500` REFUSE; pool 2 would admit. The complete request must fail and pool 2 must show no leaked reservation.
6. Stale generation: observed `g=7`, current `g=8` -> REFUSE with stale receipt; no mutation.
7. Expiry: an unconverted reservation expired at `t+60`, checked at `t+61` before reconcile -> still counted, REFUSE; after reconcile marks it EXPIRED, only `R` is retired. A converted allocation is never released by expiry; reaping by id without generation is the negative control.
8. Overflow: `A=u64::MAX-10, N=100` -> checked add fails -> REFUSE, no wrap.
9. Duplicate backing inventory: one device listed as pool X `U=800` and pool Y `U=800`, same backing -> capacity is 800, not 1600. A 1000-byte request must be refused.
10. Reconciliation mismatch: observed free `100` vs ledger free `300` -> discrepancy receipt and admission block. Observed free `500` vs ledger `300` -> do not silently inflate.
11. Competing requests: `U=1000, H=100, A=700, R=0`; two requests `N=200`. Each alone: `1000 <= 1000` admits. If both committed: `1200 > 1000`. Atomic admission must commit exactly one and refuse the other.
12. Distinct allocations versus aliases on one backing: `U=1000, H=100`. Two distinct allocations `X=200` and `Y=300` on backing `b` -> `A_b=500`; deduplicating by backing id to 300 would under-count. A second pool view aliasing `X` (same allocation id) adds 0 -> `A_b` stays 500. Request `N=500`: `500 + 0 + 500 + 100 = 1100 > 1000` REFUSE (oversubscription refused); with `N=400`: `1000 <= 1000` ADMIT.

## Falsification and acceptance criteria

Stale inventory, unsupported driver/kernel, duplicate physical pool, integer overflow, reservation race, oversized KV, OOM, cancellation, lease expiry, crash/recovery, unavailable fallback, concurrent sessions, no silent external routing; compare actual allocations against estimates.

Inspect existing implementation first; report exact commands, versioned artifacts, PASS/FAIL/SKIP/UNKNOWN, limitations and independent review. A proposal or draft PR is not evidence of implementation or acceptance. Promotion requires the project's existing review and approval gates.
