# Deferred selective context and qualified inference routing

Date: 2026-12-09
Status: PROPOSED / RESEARCH ONLY / HOLD IMPLEMENTATION / NOT EMPIRICALLY QUALIFIED
Authority: Owner chat instruction 2026-12-09: "REGISTER ALL ADRS, ISSUES AND PRS ACCORDINGLY. REPORT BACK." Registration only; no ratification, implementation, execution, merge, publication or expenditure.
Base commit: `a2bf5e44907c7947d07483ed99842cdd9bf01848`

## Existing lineage
Model-layer positioning; agent-evaluation/memory ADR; existing resource-bound inspection, bounded judgment escalation and specialist lifecycle.
Existing issue owners: [#133](https://github.com/prometheosai/prometheos-lite/issues/133), [#142](https://github.com/prometheosai/prometheos-lite/issues/142), [#364](https://github.com/prometheosai/prometheos-lite/issues/364), [#368](https://github.com/prometheosai/prometheos-lite/issues/368), [#370](https://github.com/prometheosai/prometheos-lite/issues/370).
Existing PR lineage (open or historical; untouched): [#341](https://github.com/prometheosai/prometheos-lite/pull/341), [#361](https://github.com/prometheosai/prometheos-lite/pull/361), [#365](https://github.com/prometheosai/prometheos-lite/pull/365), [#369](https://github.com/prometheosai/prometheos-lite/pull/369), [#371](https://github.com/prometheosai/prometheos-lite/pull/371), [#375](https://github.com/prometheosai/prometheos-lite/pull/375).
Additive proposal; preserve canonical decisions and existing issue owners; no duplicate implementation architecture.

## Registered work units
| ID | Existing owner | Proposed scope and future acceptance |
|---|---|---|
| LITE-SSA-01 | #133 | Qualified long-context provider policy: measured effective context, privacy, capability, memory and complete costs. |
| LITE-SSA-02 | #142 | Optional Mnemosyne adaptive retrieval integration; Lite retains final ContextBundle assembly, versioned evidence and omissions. |
| LITE-SSA-03 | #364/#365 | Bounded inspection with metadata-first selection and explicit exhaustive fallback for mandatory checks. |
| LITE-SSA-04 | #368/#369 | Bounded reasoning escalation with eligibility, budget, abstention and independent verification. |
| LITE-SSA-05 | #370/#371 | Bounded context prefetch under host lease, cancellation, version and authority restrictions. |
| LITE-SSA-06 | #133 | Complete per-attempt inference/retrieval receipts: routing, cache, prefill, decode, transfer, fallback, verification and retries. |

## Qualification
Pin exact sources, model/backend, input, policy, seeds, resource envelopes and evaluator. Compare fixed/adaptive/reference paths at matched complete cost; measure correctness, coverage, recall, false acceptance/rejection, latency, memory, selection/index build, transfers, cache, prefetch, fallback and failed work where applicable. Include stale, denied, conflicting, absent evidence and cancellation controls. Independent Foundry verification and Research admission where applicable; absent evidence NOT RUN/UNKNOWN; no probabilistic grant of authority.

## Boundaries
PR #341 priority and exact candidate unchanged. Preserve post-PMF #142, existing deferred status, security and execution holds. No provider activation, dependency, runtime, inference or implementation.

## External references and limits
Academic SSA https://arxiv.org/abs/2511.20102 / https://github.com/zhenyi4/ssa; independent SSA https://github.com/jonsmirl/ssa; commercial SubQ https://subq.ai/introducing-subq-savant; Appen https://www.appen.com/research/benchmarking-subquadratics-latest-model-ssa-kernel (distinct lineages; vendor/kernel evidence not general model qualification).
Quest https://arxiv.org/abs/2406.10774; MInference https://github.com/microsoft/MInference; MoBA https://github.com/MoonshotAI/MoBA; Routing Transformer https://aclanthology.org/2021.tacl-1.4/; DeepSeek https://arxiv.org/abs/2512.02556; Qwen https://github.com/QwenLM/Qwen4; MiniMax https://github.com/MiniMax-AI/MSA; InfLLM https://github.com/OpenBMB/InfLLM; RLM https://arxiv.org/abs/2512.24601; lower bounds https://arxiv.org/abs/2302.13214; RULER https://github.com/NVIDIA/RULER; SCBench https://arxiv.org/abs/2412.10319.
Verify source revision, rights and applicability independently before use. Application-level selection is analogous to, not identical with, attention. Local error bounds are not task correctness guarantees. No evidence of success or new authorization.
