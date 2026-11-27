# Translation: what is emitted, and when

No image is translated as a whole any more. `koinevm translate` emits a bootstrap: the address
space, the soft page table, the stack, the data segments of the program and of its loader, the
register file as globals, the access helpers, the dispatcher, and an empty dispatch table. Every
instruction arrives while the guest runs.

## What a page costs

A miss is one `page <image> <base> <pc>` request over the pipe to the translator child. The
translator decodes the page, discovers regions from the page's own entry points and from the address
that asked, emits them into one module, and the host compiles it, instantiates it, installs its
dispatch words and resumes. A page the guest wrote is answered from memory instead of the file; a
page the guest generated is `-` in place of the image.

A whole image is translated only by `koinevm gaps`, whose subject is what the emitter refuses, and
nothing runs its output.

## What it measures

On this machine, 2026-11-22, warm bootstrap cache, `bash tests/run.sh` at 148 passed 0 failed.

| program | before: whole image | after: page by page |
|---|---|---|
| `/bin/true` | 17 pages, 1.1 MiB wasm, 0.19-0.22 s | 43 pages, 2.8 MiB, 0.28-0.31 s |
| `git --version` | 60 pages, 3.6 MiB, 0.53-0.61 s | 123 pages, 7.5 MiB, 0.36 s |
| `python3 -c 'sum(range(200000))'` | 289 requests, 121 pages, 12.7 MiB, 0.82-1.10 s | 597 requests, 414 pages, 32.8 MiB, 1.22-1.27 s |
| `bun --version` | a 1.37 GB module, which V8 refuses | 2.4 s |

The module an image needs at startup fell from 22.5 MB to a bootstrap for git and from 26.6 MB to
6.8 MB for python3, which is what makes bun run at all.

## What a process costs

A hundred `/bin/true` runs from a guest shell, which is a fork and an exec each, measured on the
same machine and the same host:

| | 4 GiB of address space | 128 GiB |
|---|---:|---:|
| whole image | 3.57 s | 32.3 s |
| page by page | 3.67 s | 44.9 s |

Two things came out of that, and both are gone. Page-by-page translation used to cost about 130 ms
per exec at 128 GiB, because more pages are translated per process, and the address space itself was
the bigger item: 290 ms of every exec was the 32 memories it was carved into. The address space is
one `memory64` memory of 16 GiB now (`docs/recompile.md`), so there is nothing left to instantiate
per memory and the space is the engine's whole reservation.

The bootstrap carries one byte of page table per 4 KiB guest page, so its cost follows the address
space and nothing else: 1.7 ms at 4 GiB, 4.0 ms at 16, and 19-24 ms at 128, for a 49-instruction
program either way. The default is 16 GiB.

## What the numbers say

A run pays for the code it reaches, and a program that reaches little of a large image wins: git is
35% faster. A program that reaches much of its own code loses, because the unit is expensive: python
translates 414 pages at about 0.8 ms each, 417 ms of translator and 64 ms of install, where the whole
image cost 213 ms to translate once.

Three costs are now visible that the whole-image path hid:

- **A page is translated once per entry.** The cache key is the pc that asked, so a second entry into
  a page already translated re-emits it: 183 of python's 597 requests, about 10 MiB and 130 ms.
- **A page's regions run past the page.** A module built for one page holds blocks from the two pages
  above it, which is why lazy python emits 32.8 MiB where the whole image emitted 26.6.
- **One request per miss.** 597 round trips for python, each a pipe hop plus a compile, synchronously
  inside the session loop.

None of the three is fixed here. They are the measurements that decide what to fix.
