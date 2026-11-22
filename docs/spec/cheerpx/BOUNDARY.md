# Clean-room boundary: studying CheerpX's shipped runtime

Agreed 2026-11-22, before anything of the original was read in this chat.

## What this is, and what it is not

Not a rebuild. We are not producing an x86 machine, and no part of CheerpX is being replaced. The
original is a **design study**: read the runtime they ship to browsers, extract the mechanisms and
the numbers behind them, and hand a planner a description of those mechanisms so it can decide what
changes KoineVM (AArch64 → wasm, Rust) needs.

The clean-room discipline applies because the original is proprietary and our result is not:
everything downstream sees is a document, never their code, strings, identifiers, assets or symbol
names.

## Cast and wall

Three roles, and a reader that never sees what it is writing for:

| Role | Who | Reads | Writes |
|---|---|---|---|
| Reader | agent `reader-cx` | the original only, plus this document | `docs/spec/cheerpx/learnings.md` |
| Auditor | agent `wall-auditor` | neither side's source; only checks overlap mechanically | `docs/spec/cheerpx/audit.md` |
| Planner | agent `planner` | `learnings.md`, `audit.md`, and our repo | `docs/spec/cheerpx/plan.md` |

Rules that keep the wall standing:

- The reader does **not** open our code, our docs, or our git history. Its only repo read is this
  file. It cannot read what it is writing for, so it cannot write the change list, and it cannot
  tune the spec towards an implementation it has seen. The plan comes from the planner, from the
  spec alone.
- The planner is started fresh, with no transcript of the reading phase, and never sees the
  original. Where the spec is silent, it asks the user, not the reader.
- The reader and the planner never exchange messages. `learnings.md` is the only channel.
- The auditor reads neither the original as a subject nor our code as a subject. It fetches both as
  data and checks for carried-over expression: verbatim runs, distinctive identifiers, unusual
  strings, structural copies. Its verdict gates the handover to the planner.

## What the original is, and our rights over it

CheerpX 1.4.0, served from `cxrtnc.leaningtech.com`, closed source and proprietary (see
`docs/prior-art.md` §1). Their Community Licence is free for *technical evaluations* against credit,
and study of what the CDN ships is exactly that. Nothing is vendored, self-hosted, reproduced or
redistributed: the artefact stays in `/tmp` and out of the repo, and the result carries no expression
of theirs.

This is not a clone for resale, not licence, DRM or paywall defeat, and not a reimplementation of
their product. The premise is that the *techniques* — tiering thresholds, dispatch shape, address
space layout, invalidation — are ideas, and that writing them down in our own words is lawful study
of a published artefact.

## What the reader must answer

Behaviours and numbers, not their names for them. In each case: what it achieves, how it is
observable, and the cost or limit that made them choose it.

- the codegen unit: granularity, what enters one, how many exist, when one dies
- control flow: how a guest branch becomes wasm control flow, what a fallback for the irreducible
  case costs
- indirect branches and returns: dispatch, tail calls, the guest-PC → code mapping
- the code cache: what keys it, how it is shared, what invalidates it
- self-modifying code: how a write to translated memory is noticed
- the address space: guest VA to linear memory, bounds, `mmap`, protection bits, page size handling
- registers and the ABI between translated regions
- syscall interception: how a guest reaches the host, what is inlined, what traps
- tiering: interpreter to JIT thresholds, counters, what a compilation is allowed to cost
- threads and processes: workers, shared memory, scheduling, signals
- devices: filesystem and network backends, block sizes, caches, on-demand fetch
- which wasm features they rely on, and which they avoid, with the reason

## Must not cross the wall

- their code, snippets, comments or strings; their identifiers, class or function names, their wasm
  import and export names, their file names used as labels
- their assets, keys, endpoints beyond the one URL studied
- pseudocode. If a section reads like a program, it belongs to the reader and stays out
- "this is how they do it" as a justification. The spec says what is achieved and what it costs.

Role names are allowed where a mechanism needs one ("the code cache", "the dispatcher"); their
spelling of it is not.

## Out of scope, each with its reason

| Left out | Why |
|---|---|
| their x86 interpreter and decoder | our ISA is AArch64, and reading their decoder teaches nothing transferable |
| their cloud, licensing and attestation paths | not lawful to reimplement, and not needed |
| their wasm-side runtime, compiled from C++ | we are a Rust host; the mechanism is what matters, not the placement |
| reproducing their API surface (`Linux`, devices, `CloudDevice`) | we are not shipping a CheerpX-compatible API |

## The deliverables, in order

1. `docs/spec/cheerpx/learnings.md` — the reader's spec, in the language of behaviour and numbers.
2. `docs/spec/cheerpx/audit.md` — the auditor's finding on whether anything carried over.
3. `docs/spec/cheerpx/plan.md` — the planner's plan for KoineVM, from the spec alone: what changes,
   in what order, what it buys, what it costs, what it replaces. A plan, with no implementation in
   this phase.

Licence of our result: MIT (`LICENSE`).
