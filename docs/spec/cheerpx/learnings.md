# CheerpX 1.4.0: runtime mechanisms and measured costs

## Scope and evidence

The subject is the browser runtime at `https://cxrtnc.leaningtech.com/1.4.0/cx.esm.js`, including the chunks and WebAssembly binaries it references. Static reading was combined with a technical evaluation in the available WebKit browser under COOP and COEP. The evaluation ran static 32-bit command-line guests, intercepted WebAssembly construction, and retained generated modules only in `/tmp`.

Repeated-run figures below are measurements of those workloads, not general service guarantees. Timings are particularly sensitive to instrumentation and browser compilation caching. Numbers without an offset are dynamic measurements. Offsets refer to byte positions in the published artefact named by the citation.

The central design is a software address space plus two related forms of code production. A lazy decoder-specialist path emits very small modules synchronously. A deferred path emits batches and larger control-flow regions. All of these share one instance of a 700 MiB linear memory; generated modules have no JavaScript host imports. Their only import is that memory, and calls back into the runtime go through an eight-entry helper area in function tables.

## 1. The codegen unit

### Decoder specialists

A specialist represents one decoded instruction shape, not one guest address. One module normally contains one function. Its table has nine entries: eight reserved for runtime helpers and one for the generated operation. The observed modules accept two 32-bit arguments and return one 32-bit result. A tight set of instruction shapes exposes no guest address in its module interface or exports.

A simple command that printed one line created 181 non-startup specialist modules, totaling 57,528 bytes. Their sizes were 153–826 bytes in that run, with a 305-byte median. A loop-heavy run created 273 specialists totaling 89,177 bytes, sized 136–826 bytes with a 317-byte median. Startup also constructs a 98-byte capability probe and an 843-byte dispatch module.

Specialists are instantiated synchronously in the execution worker. Measured construction was usually 0.02–0.28 ms; a small number cost 0.5–1.36 ms under instrumentation. This path avoids a generic decode on subsequent uses but pays one WebAssembly module and one table for almost every individual function. Loading is therefore incremental: work is proportional to encountered shapes, not executable size. `artefact cxcore.js@14705`, `artefact cxcore.js@18711`.

### Deferred batches and structured regions

Deferred compilation uses two visible shapes:

- Two ordinary batches in the loop-heavy run contained **101 functions each**, in modules of 19,027 and 21,426 bytes. Their tables had 109 entries, exactly eight helpers plus 101 functions. One contained function bodies of 34–642 bytes, with a 157-byte median.
- Structured-region modules contained 7–10 functions, depending on the region. Eleven deferred modules in that run totaled 179,047 bytes and ranged from 1,083 to 33,845 bytes. Their median size was 15,633 bytes. Structured function bodies were much larger than specialist bodies; one 33,845-byte module had bodies from 414 to 7,370 bytes.

The simple command had produced one additional 18,792-byte deferred batch after deferred work settled. The loop-heavy run reached 286 generated modules and 269,165 emitted bytes in total, versus 77,261 bytes for the simple command. These counts include work completed immediately after guest exit while the runtime stayed alive.

Deferred module bytes are sent to the browser thread and compiled asynchronously, then returned as a compiled module to the worker. This moves native WebAssembly compilation latency out of the execution worker without moving guest execution to the browser thread. Sample asynchronous compilation usually completed in 0.34–0.48 ms; one 1,083-byte complex unit took 2.04 ms and one 14,269-byte structured unit took 3.46 ms. These are browser measurements, not compiler budgets. `artefact cx_esm.js@99752`.

Instantiated modules live in a slot array. Empty slots are reused after release. A table maps linked targets into every live module, so adding one compiled target does not force all existing modules to be regenerated. Function bodies die by being unlinked: dependents are patched back to a fallback entry, and a module slot becomes reclaimable when no live translation needs it. Other live functions in the same module can survive the removal of one target. No whole-program finalization point exists. `artefact cxcore.js@17565`, `artefact cxcore.js@17642`, `artefact cxcore.js@18100`.

**Unverified:** Exact batching limits and the largest region accepted by the compiler. Observed 101-function batches are evidence of the shape, not proof of a universal limit of 100 plus one sentinel. A stress workload that varies region instruction count and compile concurrency would establish both.

## 2. Control flow

The small functions use explicit conditional branches for local decisions. Exits and exceptional paths commonly become indirect calls or tail calls through the function table. Direct transfers that remain inside a larger region become WebAssembly `if`, `br`, `br_if`, and `loop` structures. Guest state therefore does not require a return to a JavaScript dispatcher at every instruction boundary.

The 19,027-byte ordinary batch illustrates the ordinary shape: 119 `if` instructions, 125 `br_if` instructions, 126 indirect calls, 74 indirect tail calls, and only one loop across 101 functions. The 33,845-byte structured module illustrates the regional shape: ten functions contained 399 `if` instructions, 226 `br_if` instructions, 372 `br` instructions, and 15 loops. It had 258 indirect calls but no indirect tail calls. That cost is visible in the larger binary and in the explicit branch/state plumbing around the region dispatcher.

Backward control flow that can be enclosed in a region gets a WebAssembly loop. Hard or incompletely recovered shapes retain an explicit loop with exits and indirect calls. This shifts the cost away from rebuilding the WebAssembly operand stack at every guest edge; the cost is extra branches and helper calls within the region.

A separate alternate core removes **120 direct tail calls** and **304 indirect tail calls** from the published runtime. The ordinary core contains both forms; the alternate contains none. This is the fallback for engines without the tail-call feature. Across the two cores, the alternate has 121 more direct calls and 304 more indirect calls, replacing tail transfers with a caller frame and a later return rather than an endless tail chain. The alternate core has 4,097 defined functions versus 4,099, while keeping the same 700 MiB memory and 2,744-entry initial table. No tail-call latency comparison was measured.

Unsupported or precision-sensitive instruction behavior remains in a precise execution path rather than being forced into a structured unit. Decoder fan-out is also bounded: one installation helper reports whether a specialist covers more than **100 of the 65,536 dispatch keys**, and the caller has a separate path for that case. The exact downstream choice for a high-fan-out operation was not established. This 100 is a dispatch-table guard, not the loop-hotness threshold. `artefact cxcore.js@19421`, `artefact cxcore.wasm@1890526`, `artefact cxcore.wasm@1890574`.

A generated module that fails asynchronous WebAssembly compilation is not silently installed. The failure path exposes the generated bytes through the JIT failure reporting path. `artefact cx_esm.js@104397`.

**Unverified:** The complete set of instructions and control-flow constructs deliberately denied to each compiler tier, and the elapsed-time cost of irreducible regions and the no-tail-call core. Targeted control-flow fixtures and a browser lacking tail calls would quantify them.

## 3. Indirect branches and returns

Dispatch is layered by purpose:

1. A **65,536-key decoder table** resolves two input bytes, after masking for fields that do not change the operation. The full generated table has 65,544 entries because the eight runtime helpers precede it. Default entries point to a generic operation; masks install specialists only at matching keys. This avoids an array with holes and a fresh decoder decision for every execution.
2. A separate translation map associates guest execution addresses with generated functions. That map is outside the generated module's public interface. Guest addresses are not exported WebAssembly function names.
3. Function tables are patched when targets arrive or leave. A dependent caller can therefore point at its target directly, while the same slot returns to a fallback when the target is invalidated. The central runtime table starts with **2,744 entries** and grows by **1,000 entries** when a new block is needed. A single generated unit table is fixed at eight helpers plus its own functions. `artefact cxcore.js@17832`, `artefact cxcore.js@18386`, `artefact cxcore.js@19513`, `artefact cxcore.js@12638`.

Tail calls make a chain of cross-unit transfers independent of the WebAssembly call-stack depth. The ordinary core itself uses the same convention for dispatch-heavy paths. With tail calls disabled, the alternate implementation preserves semantics using normal calls and returns.

A guest call and a guest jump differ in guest semantics, not in the helper ABI. A call also writes its return address to the guest stack; a return obtains the target from that stack. Both can end at the same PC-to-function dispatch machinery. An optimized region may keep a statically proved direct edge internally, but arbitrary computed targets still need the translation map. Ordinary local helpers and high-level runtime services use the same two-argument, one-result table-call convention as generated code.

The cost at an unoptimized boundary is an indirect table transfer plus whatever guest state must be read or committed. A linked direct target avoids a guest-PC hash lookup in generated WebAssembly; linking and invalidation perform that work in the runtime instead. A miss goes to fallback code, which can compile or interpret before target installation.

**Unverified:** Special handling for return-address prediction or a shadow return stack. Structured samples alone cannot establish whether such a predictor exists in the runtime metadata.

## 4. The code cache

There are two keys with different sharing behavior:

- Decoder specialists are selected by instruction-shape masks and values over the 16-bit dispatch space. The same specialist can cover many guest addresses and many dispatch keys.
- Region translations are attached to execution addresses and their associated mapping and mode state. WebAssembly modules expose only a table, not their cache keys. Invalidation replaces dependent entries with a fallback rather than trying to edit WebAssembly code in place. `artefact cxcore.js@18100`.

Within one execution worker, completed modules are retained in a sparse instance array and linked into dependent modules. Repeated execution of the same binary in a fresh child process did not regenerate the 19,027-byte and 21,426-byte batches. It did regenerate a 1,083-byte deferred unit in the observed race between exit and reuse. This demonstrates that at least some compiled state survives process exit in the containing runtime; it does not identify a pathname, inode, or guest-PC key by itself.

The cache is not a content-addressed module store at the JavaScript layer. The 181 specialists from the simple run included 179 distinct byte sequences; two were emitted more than once, one three times. Metadata determines reuse, not a global hash of emitted bytes.

The central table grows geometrically in **1,000-function increments** and released instance slots are reused. No byte quota or time-based eviction was present in the examined installation path. This is materially different from an LRU: common code stays linked, while code unmapped or invalidated by writes is explicitly removed. Module and native-engine memory also dwarf the emitted-byte totals because every specialist has its own module and table.

JavaScript does not share one module-instance array across workers. Each worker owns its instance references and function tables, while linear memory is shared. A compiled module can be posted between workers, but no independent second-tier inter-worker reuse test was completed. `artefact cxcore.js@17565`, `artefact cxcore.js@17642`.

**Unverified:** Any hard code-memory ceiling, an eviction policy under sustained unique code, exact region keys across `fork`/`exec`, and whether workers already running threads ever install the same physical compiled module. A long workload with unique executable pages, a fork/exec sequence, and simultaneous threaded compilation would confirm them.

## 5. Self-modifying code

Invalidation is explicit and software-driven. The runtime has separate watched-write paths for 1-, 2-, 4-, and 8-byte stores. Translation records retain links in both directions: a target knows its callers, and a caller's table slots know which target they reference. When a translation is removed, dependent callers are repointed to a fallback entry; recompilation can then link them again. Deleting a single function does not require discarding unrelated functions in its module. `artefact cxcore.js@17832`, `artefact cxcore.js@18100`, `artefact cxcore.wasm@1897070`, `artefact cxcore.wasm@1897250`.

Generated memory accesses include fast descriptor/sentinel checks and helper exits. This is the opportunity to distinguish ordinary writable mappings from translated or protected mappings without placing a host call after every load. A write that overlaps translated code must remove every overlapping translation, not merely the exact instruction-shaped specialist for the modified opcode.

The cost is dependency bookkeeping on translation and memory-state checks on execution. The benefit is precise reuse of the unaffected graph instead of a global code-cache flush.

**Unverified:** The exact invalidation granularity and whether all store widths route through watch checks on every path. The static watcher exists, and unlinking is directly observable; the complete set of direct stores that can precede it is not. A test that writes one byte at the start, middle, and end of translated regions would establish overlap granularity. A concurrent writer test is also required before assuming immediate visibility in another worker.

## 6. The address space

The runtime core and every generated module import the **same shared 32-bit linear memory**, with both initial and maximum set to **11,200 WebAssembly pages**. At 65,536 bytes per page this is **734,003,200 bytes (700 MiB)**. The maximum cannot grow. Guest virtual address width is therefore independent of host linear-memory capacity: the guest map is sparse and translated, not a promise to reserve four GiB linearly. `artefact cxcore.js@125409`.

A fast address-translation fragment in generated code does three things rather than treating guest VA as a raw linear offset. It masks an effective address with **0x000fffff**, consults a 32-bit descriptor selected with **0x000fffc0**, then combines the selected base and offset. The descriptor index advances every **64 effective-address bytes**, giving 16,384 descriptor positions per MiB. A boundary comparison at **124** and a distinguished descriptor value force helper calls for exceptional accesses. Those helpers implement mapping, permission, special-memory, and fault cases before a physical access is attempted. `dynamic structured-unit measurement`.

This makes loads and stores more expensive than plain WebAssembly memory access on a miss, while keeping the common path in generated code. WebAssembly bounds traps protect the 700 MiB host allocation, not guest page permissions. Guest protection, unmapped pages, copy-on-write, and file-backed mappings must be enforced in the software map and helpers.

Compilation and invalidation use explicit mapping flags and retain file/device association for mappings. A generated access to a special mapping leaves the fast path. Address overflow is also not delegated to 64-bit pointers: effective addresses are 32-bit and high bits are handled by the mapping machinery.

**Unverified:** The guest `mmap` granularity and complete protection layout. The observed 64-byte descriptor quantum is a fast-map fragment, not proof of the guest page size; the WebAssembly 64 KiB page is also unrelated. Exhaustive `mmap`, `mprotect`, unaligned cross-page access, and forced-OOM tests would establish guest page size, exact fault semantics, and behavior when the fixed 700 MiB allocation is exhausted. Past the fixed linear maximum, growth cannot succeed; which guest-visible allocation fails first was not measured.

## 7. Registers and the ABI between translated regions

Every observed generated function has the same type: **two 32-bit parameters and one 32-bit result**. Generated modules import no register object, helper function, or global. A pointer-like argument selects runtime/thread state, and the other carries instruction or transfer context. The generated table contains the helpers needed to leave the fast path. `dynamic module ABI measurement`.

Guest general registers, lazy condition-code state, stack, and host mapping metadata live in memory. Wasm locals hold decoded fields, effective addresses, arithmetic intermediates, and branch state only within a unit. Arithmetic samples store the previous operation and operands back to memory so condition codes can be resolved later instead of eagerly materializing every flag. There is no long-lived WebAssembly register file shared across modules.

At an intra-region edge, a local can remain live and the next block can branch directly. At a cross-unit edge, state not guaranteed by the receiving region must be committed, then the uniform table ABI supplies the transfer. The result value provides a compact outcome/successor result for the runtime. A helper or fault exit therefore has one predictable signature even when the surrounding translated control flow is complicated.

The ABI saves compilation coupling and allows arbitrary function relinking. Its cost is memory traffic and indirect calls at region boundaries. The code is designed to amortize this by making regions larger while leaving all slow paths with the same escape route.

**Unverified:** The complete architectural-register frame layout and which registers have alternative incoming-state versions of a region. Debug register snapshots at entries and exits would settle that ABI detail.

## 8. Syscalls

A guest syscall is an instruction-level transition into the runtime, not a browser API call. Simple kernel work stays in the core WebAssembly instance: process metadata, descriptor bookkeeping, pseudo-files, memory-map manipulation, and some time queries do not require a JavaScript message. The guest's register state is available through the same memory-resident state used by translated code.

A table helper handles traps, slow memory, interrupt-like instructions, and transitions that current generated code cannot inline. At that point the core dispatches the operation, chooses an immediate result or suspends the execution context, and only then calls the JavaScript device layer if needed. Ordinary synchronous syscalls avoid structured cloning and browser-thread messaging.

Filesystem, networking, console, display, and delayed timing operations cross to JavaScript. They use messages and completion state to resume the proper execution context. Blocking guest I/O is therefore asynchronous below the ABI without requiring every guest thread to be a browser thread. The JIT failure path and deferred compilation also reuse the same worker-to-browser-to-worker transport but are not guest syscalls. `artefact cx_esm.js@99752`.

A dedicated timing worker waits on shared atomic fields with a deadline supplied by the runtime. On timeout it updates the shared clock, posts a wakeup, and continues waiting. There is no fixed JavaScript polling interval in that worker. This provides sleep, timeout, and clock behavior while a core worker is running WebAssembly and cannot service browser timers. `artefact workerclock.js@0`.

The boundary cost has three levels: arithmetic and local state changes in a translated unit; an indirect helper call into the core; and, only for actual external devices, asynchronous messages and buffer movement. The last level also imposes host-event-loop latency and potential copying, especially for read-only HTTP data and console output.

**Unverified:** The exact set of syscalls with generated fast paths and which device operations require data copies versus shared-memory access. Instrumenting `int 0x80` sites by syscall number would establish them.

## 9. Tiering

Four execution forms are present, with different purposes:

1. A precise fallback executes behavior not represented efficiently by a generated unit.
2. The decoder-specialist generator emits one tiny operation synchronously and then reuses it through the 16-bit dispatch table.
3. Deferred ordinary generation emits larger modules asynchronously, including the observed 101-function batches, to amortize module construction and native compilation.
4. Structured-region generation places repeated control flow into loops and regions and adds engine compilation hints and branch-hint metadata.

The shell-loop experiment gives one concrete promotion threshold. Zero, one, and ten loop iterations produced only the same three ordinary deferred modules as shell startup. **Eleven iterations caused the first structured-region module**, of 14,269 bytes and ten functions. Fifteen and twenty iterations also produced one structured module; fifty produced four and 100 produced eight. This workload is consistent with promotion after ten hot executions, before asynchronous compilation is exposed at iteration eleven. It does not prove that every region uses the same counter.

Async generation lets control return to execution before native compilation and installation finish. A second run can therefore encounter either a linked target or an outstanding/pending unit; this explains why endpoint-only measurements can otherwise look nondeterministic. Large region compilations carry browser-engine compilation hints. Specialist creation carries branch-hint metadata but not the full deferred-compiler machinery.

Compilation is budgeted in both time and shape. Specialists stay small enough for sub-millisecond synchronous creation. Deferred modules cap observable batches at 101 functions in the samples, and high-fan-out decoder coverage takes a separate path above 100 dispatch keys. The region compiler's time budget was not visible as a counter; measured compile completion is a result, not the budget.

**Unverified:** Exact counters, whether ten applies to calls as well as loop backedges, the relationship between generation and installation queues, and a strict elapsed-time region budget. Vary iteration counts around ten for a call-only and a backedge-only guest while logging request, compile-complete, and link times.

## 10. Threads and processes

A new single-threaded runtime created two workers: one containing the core and one dedicated clock. The browser thread owns JavaScript filesystem and device backends. It is not the guest CPU. Both core workers operate over the same 700 MiB shared memory protocol where required. `artefact cxcore.js@125409`, `artefact cx_esm.js@101577`.

Each guest execution context has its own resume state and pending host operations. Slow operations suspend that state, allowing others to run; on completion the browser side posts the reply and resumes it. The runtime supplies signal-handler registration per process and marks pending execution state to take delivery at a safe point. A generated fault or helper exit supplies the required precision boundary; arbitrary external interruption of a WebAssembly instruction is not attempted.

The core has an exported thread-entry path and per-context function-table state. Worker-side module tables are distinct even though memory is shared. This is the mechanism that lets linked code point to context-specific helpers and translations while still referring to common linear addresses.

The timing worker implements deadline waits and wakeups with JavaScript atomics; the generated-code samples and the runtime core did not use WebAssembly atomic opcodes. Shared memory is therefore not evidence of WebAssembly-thread atomics being required for every translated operation. `artefact workerclock.js@0`.

**Unverified:** Worker count under real guest multithreading, scheduler quantum, cross-worker preemption, signal latency, and the degree of code-cache sharing during a `clone` or `exec`. The public runtime needed no special guest flags for the measured single-threaded programs, but this study did not create a genuine parallel guest workload. Those tests would establish the threading design rather than infer it from the core interface alone.

## 11. Devices

### Read-only HTTP and on-demand file data

Two on-demand granularities dominate: **128 KiB** for byte-range file retrieval and **1 MiB** for browser-persistent file contents.

The on-demand web filesystem uses 128 KiB chunks. It requests the first chunk while discovering small-file metadata, so a file within that size can finish discovery and first read in one response. Later reads request only ranges containing missing chunks. Loaded chunks stay attached to the open file object, and a read combines as many missing contiguous chunks as needed rather than fetching the entire file. Directory listings are a separate resource. `artefact cheerpOS.js@7652`, `artefact cheerpOS.js@16645`, `artefact cheerpOS.js@18558`.

A second remote-chunked block backend also divides the image at **131,072 bytes**, identified by a shift of 17 on block offsets. Writes and image serialization reuse that granularity; overlay code reads neighboring chunks where needed. This is a transport/cache quantum, not a guest disk-sector requirement. `artefact cx_esm.js@12035`, `artefact cx_esm.js@66841`.

A raw byte backend performs a two-byte-range initialization request to validate range support and discover length, then requests exact ranges on demand. It rejects lengths above **2 GiB** and requires a version validator through standard HTTP metadata. That validator prevents a changed remote resource from being mistaken for the image previously described by its URL. It does not create a persistent offline copy. `artefact cx_esm.js@5338`, `artefact cx_esm.js@56493`.

### Memory, persistence, and eviction

The IndexedDB-backed filesystem stores file data in **1 MiB chunks**. Read and write paths index into those chunks by a 1,048,576-byte divisor; modified data is committed on file close. This keeps individual transactions bounded and makes persistence independent of the core's fixed linear-memory size. `artefact cheerpOS.js@43976`, `artefact cheerpOS.js@44839`.

The in-memory path/inode cache is reference-counted and can replace path cache entries when a file changes. Closing the final descriptor does not synchronously free the data. It enters a queue with a **10-second grace period**; reopening within that window rescues it, while actual release requires both open and cache references to have vanished. This bounds reopen latency without imposing a fixed file-count LRU. `artefact cheerpOS.js@66798`, `artefact cheerpOS.js@68060`.

In-memory data devices and browser-persistent devices provide complementary tradeoffs: immediate immutable bytes versus durable, chunked writes. An overlay accepts slow, immutable lower data and turns modification into local 128 KiB chunk work. Neither mechanism requires a full guest image to sit in linear memory, but frequently reopened large working sets pay both JavaScript object overhead and eventual persistence costs.

### Networking

The networking layer offers browser-compatible tunnel/stream backends, with receive readiness and completion promises driving guest poll and blocking I/O. UDP handling is distinct from stream sends, and directory/socket behavior is asynchronous at the JavaScript boundary. A browser-compatible HTTP/WebSocket route and a direct full-tunnel route are separate mechanisms; neither grants arbitrary browser network access by itself.

DNS replies produced internally use a **60-second TTL**, and waits on network readiness accept the guest timeout rather than polling at a fixed global frequency. `artefact cheerpOS.js@85781`, `artefact cheerpOS.js@98100`.

**Unverified:** Backend cache-byte ceilings, eviction of fetched 128 KiB chunks while a file stays open, network packet/queue limits, and precise durability timing for all persistent devices. Workloads that exceed RAM and repeatedly reconnect would establish them.

## 12. WebAssembly features

### Required or directly relied on

- **A shared 32-bit memory**, declared at 11,200 pages initially and as its maximum. Every generated unit reuses it, avoiding copied guest memory and allowing common addresses across execution contexts.
- **Function tables and indirect calls** for both decode and cross-unit transfer. The core table grows 1,000 entries at a time; generated tables have nine or more fixed entries.
- **Typed function references with initialized tables** on the normal path. A 98-byte capability probe exercises this table form before generation. The compatibility generator can instead produce a legacy table layout.
- **Tail calls** on the normal path, including direct and indirect forms. The alternate core proves the no-tail-call configuration is maintained rather than left to fail at runtime.
- **Bulk-memory initialization**: the prebuilt core contains memory-initialization and data-drop instructions. It has no memory64 requirement.
- **Two 32-bit parameters and one 32-bit result** as the generated-function signature. This keeps table typing simple and minimizes imports. `artefact cxcore.js@125409`, `dynamic capability and module ABI measurements`.

### Optional performance metadata

Deferred code carries browser compilation-hint custom metadata and both ordinary and structured code carry branch-hint custom metadata. These annotations influence engine compilation and branch layout without changing guest semantics. Their absence in an engine reduces any performance opportunity they provide but does not change the import ABI. `dynamic generated-module measurements`.

### Avoided

Generated units use scalar 32/64-bit integer and floating-point operations, not SIMD. The examined runtime and generated units used no WebAssembly atomic opcodes, memory64, GC types, or runtime exception-handling proposal. Precise exceptions and faults return through helpers and memory state instead. The core has **100 imported functions plus one imported memory**, but a generated unit deliberately reduces this to memory alone plus tables filled after instantiation. `artefact cxcore.wasm@405`, `dynamic module ABI measurement`.

Avoiding SIMD and advanced concurrency opcodes makes validation and engine compatibility more predictable, but pushes wide vector work and synchronization into scalar code and helpers. Avoiding JavaScript imports from generated modules makes the emitted ABI stable across ordinary and structured tiers. The direct cost is table indirection at every non-inlined helper call. Tail calls and function-references features are left optional through alternate generation, while shared memory and cross-origin isolation are foundational to this configuration.

**Unverified:** Engine-specific behavior when compilation and branch hints are unsupported, and the performance difference caused by typed tables in current engines. These require side-by-side browser benchmarks rather than static inspection.

## What cannot come with it

The prebuilt x86 runtime, its instruction decoder and precise interpreter, is not transferable technology for another guest ISA. Its value includes the implementation and compatibility work for a different instruction set, not only the dispatch and invalidation mechanisms described here.

The shipped WebAssembly objects, JavaScript glue, generated-module bytes, API signatures, browser assets, and backend resource layouts are proprietary expression and are not prerequisites for the mechanisms. A clean implementation can retain the sparse software map, lazily generated instruction and region tiers, fixed helper ABI, patching/invalidation graph, and on-demand devices without a compatible public API or file format.

Hosted cloud services, access control, and server-specific tunnel and metadata services are outside the browser mechanisms. Depending on them would add availability and licensing constraints without helping local code generation, memory translation, or deterministic execution. Browser-persistent storage and standard HTTP/WebSocket transports are available independently of those services.
