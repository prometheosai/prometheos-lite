# ADR: Deferred compact local executive and bounded capability selection

Status: Proposed / research only. Date: 2026-11-26.
Tracking: https://github.com/prometheosai/prometheos-lite/issues/366

Research package BP-07. Registration 2026-11-26. Proposed documentary research only.

## Current evidence and boundary
PR #341 is separately owned security work and is outside this non-security research registration. Issues #133 and #136 concern provenance coordination; Disktree #364 and UMA #360 are related research registrations. SOMA owns normative contracts, Foundry owns qualification, and Lite owns execution.

BotPsy-0.8B is a 0.8B tool-use model published by qvac, derived from `Qwen/Qwen3.5-0.8B` as declared by the model card. Pinned metadata observations: model repository [qvac/BotPsy-0.8B@24561e9681643eaf807fc28b0875210cb17f89c1](https://huggingface.co/qvac/BotPsy-0.8B/tree/24561e9681643eaf807fc28b0875210cb17f89c1) declares Apache-2.0, architecture tag `qwen3_5` (`Qwen3_5ForConditionalGeneration`), and the card describes a hybrid Gated DeltaNet + gated attention architecture used text-only; GGUF artifacts are in [qvac/BotPsy-0.8B-GGUFs@17bb36aa29c58fcde8e321aaaad3f2f7372aa655](https://huggingface.co/qvac/BotPsy-0.8B-GGUFs/tree/17bb36aa29c58fcde8e321aaaad3f2f7372aa655): `botpsy-0.8b-bf16.gguf` (1,516,744,160 bytes reported), `botpsy-0.8b-q8_0.gguf` (811,843,040), `botpsy-0.8b-q4_k_m-imat.gguf` (529,296,960). Publisher claims: stronger routine agent performance and the benchmark scores reported on the card; the publisher positions it for low-to-medium difficulty tasks and reports limits on difficult multi-step research and general knowledge. No independent experimental evidence exists in this project; it is not independently qualified, is English-tagged and is not for high-stakes use. Stored artifact size is not measured runtime memory; local inference is not authorization to invoke network tools. The Apache-2.0 declaration is model-card metadata, not technical qualification or independent legal certification.

## Proposed scope
Document deferred candidate only. After #341 is properly closed and separate owner authorization: evaluate Q8 via existing compatible loopback provider, parser/template pinned, deterministic capability filtering, typed arguments, preconditions, scope, budget, checkpoints and independent effects/receipt verification. Mnemosyne retrieval candidates feed Lite context assembly. No arbitrary shell, write, network, privileged action or automatic escalation. Model never grants permissions. No new harness or runtime by default.

## Acceptance and gates
Synthetic low-complexity tasks; invalid/ambiguous call, prompt injection, stale scope, malformed result, unauthorized proposal vs effect, cancellation, repeated call, failure recovery, no unintended side effects. No model downloads or execution now, no work on #341 branch or new dispatch; research explicitly deferred.

## Sources
https://huggingface.co/blog/qvac/botpsy
https://huggingface.co/qvac/BotPsy-0.8B
https://huggingface.co/qvac/BotPsy-0.8B-GGUFs

Reconcile overlapping issues before dispatch. Preserve zero-cost, security, exact-head independent review and owner gates. No host changes, merges, downloads, training, inference or production activation.

## Decision candidate
Evaluate bounded specialization against unchanged baselines. No mandatory model, normative change or unrestricted autonomy.
