# Audit: does `learnings.md` carry expression from the CheerpX 1.4.0 artefact?

**Verdict: clean.** No carried-over expression. No edits required.

Auditor: `wall-auditor`, 2026-11-22. Scope: `docs/spec/cheerpx/learnings.md` against the
published artefact, fetched to `/tmp/cheerpx-audit/` from `https://cxrtnc.leaningtech.com/1.4.0/cx.esm.js`
and every chunk it references. The artefact was handled as bytes only; no artefact file was
opened as a subject.

Artefact files checked (11): `cx.esm.js`, `cx_esm.js`, `cxbridge.js`, `cxcore.js`,
`cxcore-no-return-call.js`, `cheerpOS.js`, `workerclock.js`, `tun/direct.js`,
`tun/tailscale_tun_auto.js` (JS), `cxcore.wasm`, `cxcore-no-return-call.wasm` (wasm binaries,
1.9 MiB each). No source maps are published or referenced.

## What each check covered

1. **Verbatim runs.** Longest common substrings between the spec and every artefact file, both as
   exact characters and as word sequences. Both detectors were validated first by planting a known
   45-character and 14-word overlap and confirming detection. Result: **no run of 40+ characters
   and no word run of 12+ words exists between the spec and any file** (detected planted runs
   included cross-file repeats inside the artefact itself, so the scan is live end to end).
2. **Distinctive identifiers.** Token intersection between the spec and every artefact file,
   including the wasm import/export name space (parsed from the binaries; imports are all manglings
   under module `i`, exports are all ≤3 characters except the standard `memory`). Shared tokens are
   common English and platform words only: `memory`, `call`, `byte`, `descriptor`, `cache`,
   `WebAssembly`, `WebSocket`, `Worker`, `IndexedDB`. No camelCase, snake_case, or ALL_CAPS name of
   theirs appears in the spec. Standard wasm opcode names (`if`, `br`, `br_if`, `loop`) are platform
   spec vocabulary, not theirs. Their other real file names (`cxbridge.js`,
   `cxcore-no-return-call.js`, `tun/*`) are absent from the spec.
3. **Strings and endpoints.** Every string literal ≥4 characters in every artefact file was
   extracted and tested against the spec. Only single common words coincide (`file`, `host`,
   `path`, `exec`, `message`, `stat`). No URL, endpoint, key, header name or error text of theirs
   appears in the spec. The one URL the spec mentions (line 5, the studied entry) does not occur
   anywhere inside the artefact itself.
4. **Structural transcription.** The spec reads as behaviour, cost and measurement throughout; no
   passage is shaped like a program (no assignments, no variable names, no instruction sequences).
   Closest case, reviewed and cleared: line 99 describes the fast address-translation path as
   "masks … consults … combines" with the values `0x000fffff`, `0x000fffc0`, 64, 124. These are
   behaviour plus numbers, the stated currency of the study, and that same text also states the
   cost (helper calls on exceptional accesses). Notably those mask values do **not** occur as text
   anywhere in the artefact files - they are measurements of generated modules, so no text-copy
   vector exists even for the values.
5. **Citation hygiene.** The spec contains 45 `artefact <file>@<offset>` tokens plus 5
   `dynamic … measurement` provenance marks. Every file named is a real file on the CDN and every
   offset falls inside that file (checked against fetched sizes: e.g. `cxcore.js@125409` < 131,286
   B; `cxcore.wasm@1897250` < 1,909,833 B). All 45 are sentence-end bare citations; none is used
   as a name of a mechanism ("cxcore.js" never functions as a noun for a component). The product
   name in the title identifies the subject, as `BOUNDARY.md` itself does; the scope line cites the
   single URL that the boundary allows.

## Findings

None. Each check passed; there is no smallest edit to state because nothing needs clearing.

## Notes for the planner

- The spec's numbers are safe to rely on mechanically: its citation offsets all resolve inside real
  artefact files, and its one uncited-measurement class (tail-call counts, tier thresholds) is
  flagged in the spec itself as dynamic measurement or unverified.
- Two solver-relevant facts an implementer might want from the artefact are *not* in the spec on
  purpose, and correctly absent: the tunnel worker files and the bridge worker. If the planner
  needs their roles, it must ask the user, not the reader.
