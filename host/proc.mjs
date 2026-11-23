// The kernel's own files: a program that asks the machine about itself reads `/proc`, and a kernel
// answers out of the process table, the address space and the clock. This does the same, so a
// program that sizes itself by what the machine says sees the machine it is really running on.

import path from "node:path";
import { availableParallelism } from "node:os";

const PAGE = 4096;
/// The stack the translator laid out at the top of the first memory, and how much of it is reserved.
const STACK_BYTES = 8 * 1024 * 1024;
/// The release and the other words of `uname`, which a program is entitled to find in the same
/// spelling in both places.
const SYSNODE = "koinevm";
const RELEASE = "6.1.0-koinevm";
const VERSION = "#1";
/// The features `/proc/cpuinfo` lists, which is the ones the translator covers: floating point and
/// the vector file an aarch64 has always had. A library that reads this list picks a routine with
/// them, so naming a feature the translator refuses is a trap in the middle of a run: libgcrypt
/// takes the list at face value and its SHA-2 compression function is four words of `sha256h`.
const FEATURES = "fp asimd evtstrm";

/// Which process a name is about: `/proc/self` is this one, and a number is whichever process the
/// registry knows by it, so a program reads another process's files the way it does on a kernel.
function subject(kernel, name) {
  const m = /^\/proc\/(self|\d+)(\/.*)?$/.exec(name);
  if (!m) return null;
  const pid = m[1] === "self" ? kernel.pid : Number(m[1]);
  const target = pid === kernel.pid ? kernel : (kernel.peers?.(pid) ?? null);
  if (!target) return null;
  return { kernel: target, rest: m[2] ?? "" };
}

/// The argv a process was started with, read back out of the stack a kernel built it on: a program
/// is allowed to write to those words, and what it wrote is what it should read back.
function argv(kernel) {
  const sp = Number(kernel.meta.sp);
  const space = kernel.space;
  const count = Number(space.copyOut(sp, 8).readBigUInt64LE(0));
  const out = [];
  if (count <= 0 || count > 4096) return out;
  const ptrs = space.copyOut(sp + 8, count * 8);
  for (let i = 0; i < count; i++) out.push(kernel.str(ptrs.readBigUInt64LE(i * 8)));
  return out;
}

/// The environment, at the same place: past the argv pointers and the null that ends them.
function envp(kernel) {
  const sp = Number(kernel.meta.sp);
  const space = kernel.space;
  const count = Number(space.copyOut(sp, 8).readBigUInt64LE(0));
  const first = sp + 8 + (count + 1) * 8;
  const out = [];
  for (let i = 0; i < 4096; i++) {
    const at = Number(space.copyOut(first + i * 8, 8).readBigUInt64LE(0));
    if (at === 0) break;
    out.push(kernel.str(BigInt(at)));
  }
  return out;
}

/// The name a kernel shows for a process: the last component of argv[0], fifteen characters of it.
function comm(kernel) {
  const first = argv(kernel)[0] ?? kernel.space.images[0]?.host ?? SYSNODE;
  const base = first.slice(first.lastIndexOf("/") + 1) || SYSNODE;
  return base.slice(0, 15);
}

/// The pages the address space has mapped, which is what resident means in a space this machine
/// does not swap.
function residentPages(space) {
  return BigInt(space.resident);
}

/// The top of the stack: the top of the first memory, which is where the translator put it.
function stackTop(space) {
  return space.stackTop;
}

function utimeTicks(usage) {
  return Math.floor((usage.user + usage.childUser) / 10_000_000);
}

function stimeTicks(usage) {
  return Math.floor((usage.sys + usage.childSys) / 10_000_000);
}

function threads() {
  return 1;
}

/// `/proc/<pid>/stat`: fifty-two fields, and the twenty-fourth is the resident pages. A program
/// that finds a value here counts fields up to the one it wants, so the whole line has to be there.
function stat(kernel) {
  const space = kernel.space;
  const { total } = space.capacity();
  const fields = [
    kernel.pid, // 1 pid
    `(${comm(kernel)})`, // 2 comm
    "R", // 3 state
    kernel.ppid, // 4 ppid
    kernel.pid, // 5 pgrp
    kernel.pid, // 6 session
    0, // 7 tty_nr
    -1, // 8 tpgid
    0x400000, // 9 flags
    0, 0, 0, 0, // 10..13 faults
    utimeTicks(kernel.usage), // 14 utime
    stimeTicks(kernel.usage), // 15 stime
    0, 0, // 16,17 cutime, cstime
    20, // 18 priority
    0, // 19 nice
    threads(), // 20 num_threads
    0, // 21 itrealvalue
    0, // 22 starttime
    space.size, // 23 vsize
    Number(residentPages(space)), // 24 rss
    0xffffffffffffffffn, // 25 rsslim, unlimited
    0, 0, // 26,27 startcode, endcode
    stackTop(space), // 28 startstack
    0, 0, // 29,30 kstkesp, kstkeip
    0, 0, 0, 0, // 31..34 signals
    0, // 35 wchan
    0, 0, // 36,37 nswap, cnswap
    17, // 38 exit_signal, which is SIGCHLD
    0, // 39 processor
    0, // 40 rt_priority
    0, // 41 policy
    0, // 42 delayacct_blkio_ticks
    0, 0, // 43,44 guest_time, cguest_time
    0, 0, // 45,46 start_data, end_data
    space.brkBase ?? 0, // 47 start_brk
    Number(kernel.meta.sp) + 8, // 48 arg_start
    0, // 49 arg_end
    0, // 50 env_start
    0, // 51 env_end
    0, // 52 exit_code
  ];
  return `${fields.join(" ")}\n`;
}

function statm(kernel) {
  const space = kernel.space;
  const size = Math.round(space.size / PAGE);
  const resident = Number(residentPages(space));
  return `${size} ${resident} 0 0 0 ${resident} 0\n`;
}

function status(kernel) {
  const space = kernel.space;
  const { total } = space.capacity();
  const rss = residentPages(space) * BigInt(PAGE);
  return [
    `Name:\t${comm(kernel)}`,
    "Umask:\t0022",
    "State:\tR (running)",
    `Tgid:\t${kernel.pid}`,
    "Ngid:\t0",
    `Pid:\t${kernel.pid}`,
    `PPid:\t${kernel.ppid}`,
    "TracerPid:\t0",
    "Uid:\t0\t0\t0\t0",
    "Gid:\t0\t0\t0\t0",
    "FDSize:\t64",
    `Threads:\t${threads()}`,
    `VmSize:\t${Math.round(space.size / 1024)} kB`,
    "VmLck:\t0 kB",
    "VmPin:\t0 kB",
    `VmHWM:\t${rss / 1024n} kB`,
    `VmRSS:\t${rss / 1024n} kB`,
    `VmData:\t0 kB`,
    `VmStk:\t${STACK_BYTES / 1024} kB`,
    `VmExe:\t0 kB`,
    `VmLib:\t0 kB`,
    `VmPTE:\t0 kB`,
    `VmSwap:\t0 kB`,
    `RssAnon:\t${rss / 1024n} kB`,
    "RssFile:\t0 kB",
    "RssShmem:\t0 kB",
    `VmPeak:\t${Math.round(space.size / 1024)} kB`,
    `HugetlbPages:\t0 kB`,
    `SigQ:\t0/1`,
    `SigPnd:\t0000000000000000`,
    `ShdPnd:\t0000000000000000`,
    `SigBlk:\t${kernel.sigblock.toString(16).padStart(16, "0")}`,
    "SigIgn:\t0000000000000000",
    "SigCgt:\t0000000000000000",
    "Cpus_allowed:\t1",
    "Cpus_allowed_list:\t0",
    "Mems_allowed:\t1",
    "Mems_allowed_list:\t0",
    "voluntary_ctxt_switches:\t0",
    "nonvoluntary_ctxt_switches:\t0",
    "",
  ].join("\n");
}

/// The guest path of a host path inside the rootfs, so a program that reads a name out of here can
/// open it again.
function guestPath(kernel, host) {
  const root = kernel.files?.rootfs;
  if (!root) return host;
  const absolute = host.startsWith("/") ? host : path.resolve(host);
  const inside = path.relative(root, absolute);
  return inside.startsWith("..") ? host : `/${inside}`;
}

const perm = (bits) => `${bits & 1 ? "r" : "-"}${bits & 2 ? "w" : "-"}${bits & 4 ? "x" : "-"}p`;

/// Every mapping a guest has, low address first: the images it runs, the arena it mapped, the heap
/// and the stack. `/proc/self/maps` and `/proc/self/smaps` are the same list in two lengths.
function mappings(kernel) {
  const space = kernel.space;
  const out = [];
  for (const image of space.images) {
    out.push({ lo: image.lo, hi: image.hi, bits: 5, name: guestPath(kernel, image.host) });
  }
  for (const region of space.regions) {
    out.push({ lo: region.lo, hi: region.hi, bits: region.prot, name: region.name ?? "" });
  }
  if (space.heapBase) {
    out.push({ lo: space.heapBase, hi: space.brk, bits: 3, name: "[heap]" });
  }
  const top = stackTop(space);
  out.push({ lo: space.stackFloor ?? top - STACK_BYTES, hi: top, bits: 3, name: "[stack]" });
  return out.sort((a, b) => a.lo - b.lo);
}

function maps(kernel) {
  const out = mappings(kernel).map(
    (m) =>
      `${m.lo.toString(16).padStart(8, "0")}-${m.hi.toString(16).padStart(8, "0")} ` +
      `${perm(m.bits)} 00000000 00:00 0 ${m.name}`.trimEnd(),
  );
  return out.length ? `${out.join("\n")}\n` : "";
}

/// The same mappings with the counters `smaps` carries. What a page table here remembers is
/// whether a page is mapped at all, not whether it is dirty or how many processes share it, so a
/// mapping reports its own size as resident and, when it is writable and anonymous, as dirty.
/// Everything else a reader looks for is zero.
function smaps(kernel) {
  const out = [];
  for (const m of mappings(kernel)) {
    const kb = Math.round((m.hi - m.lo) / 1024);
    const anon = m.name === "" || m.name === "[heap]" || m.name === "[stack]";
    const writable = (m.bits & 2) !== 0;
    const dirty = anon && writable ? kb : 0;
    // A writable anonymous page is one the guest wrote, and after a `fork` it is the copy the two
    // processes share, which is the number `Shared_Dirty` names.
    const shared = writable && anon ? kb : 0;
    const privateDirty = dirty - shared > 0 ? dirty - shared : 0;
    out.push(
      `${m.lo.toString(16).padStart(8, "0")}-${m.hi.toString(16).padStart(8, "0")} ` +
        `${perm(m.bits)} 00000000 00:00 0 ${m.name}`.trimEnd(),
      `Size:           ${String(kb).padStart(8)} kB`,
      `KernelPageSize: ${String(kb ? 4 : 0).padStart(8)} kB`,
      `MMUPageSize:    ${String(kb ? 4 : 0).padStart(8)} kB`,
      `Rss:            ${String(kb).padStart(8)} kB`,
      `Pss:            ${String(kb).padStart(8)} kB`,
      `Shared_Clean:   ${String(0).padStart(8)} kB`,
      `Shared_Dirty:   ${String(shared).padStart(8)} kB`,
      `Private_Clean:  ${String(0).padStart(8)} kB`,
      `Private_Dirty:  ${String(privateDirty).padStart(8)} kB`,
      `Referenced:     ${String(kb).padStart(8)} kB`,
      `Anonymous:      ${String(anon ? kb : 0).padStart(8)} kB`,
      "LazyFree:              0 kB",
      "AnonHugePages:         0 kB",
      "ShmemPmdMapped:        0 kB",
      "FilePmdMapped:         0 kB",
      "Shared_Hugetlb:        0 kB",
      "Private_Hugetlb:       0 kB",
      "Swap:                  0 kB",
      "SwapPss:               0 kB",
      "Locked:                0 kB",
      "THPeligible:           0",
      `VmFlags: ${m.bits & 1 ? "rd " : ""}${m.bits & 2 ? "wr " : ""}${m.bits & 4 ? "ex " : ""}mr mw me ac`.trimEnd(),
      "",
    );
  }
  return out.length ? `${out.join("\n")}\n` : "";
}

/// How many CPUs the machine says it has. A program sizes its worker pools from this, so it is the
/// host's own count unless `KOINEVM_CPUS` says otherwise: guest threads are scheduled by this host
/// one at a time, and reporting one where the machine has sixteen changes what a program builds as
/// much as reporting sixteen where one thing runs.
export const cpuCount = (() => {
  const said = Number(process.env.KOINEVM_CPUS);
  return Number.isFinite(said) && said >= 1 ? Math.floor(said) : (availableParallelism?.() ?? 1);
})();

function cpuinfo() {
  const one = (i) =>
    [
      `processor\t: ${i}`,
      "BogoMIPS\t: 100.00",
      `Features\t: ${FEATURES}`,
      "CPU implementer\t: 0x61",
      "CPU architecture: 8",
      "CPU variant\t: 0x0",
      "CPU part\t: 0x000",
      "CPU revision\t: 0",
      "",
      "model name\t: aarch64 (koinevm)",
      "",
    ].join("\n");
  const list = [];
  for (let i = 0; i < cpuCount; i++) list.push(one(i));
  return list.join("\n");
}

/// The counters are the machine's own CPU time in hundredths of a second, and there is one row per
/// CPU the machine says it has: a program that sums the rows divides by the count it was given.
function statCPU(kernel) {
  const ticks = (ns) => Math.floor(ns / 10_000_000);
  const user = ticks(kernel.usage.user);
  const sys = ticks(kernel.usage.sys);
  const idle = Math.round(process.uptime() * 100);
  const per = [];
  for (let i = 0; i < cpuCount; i++) per.push(`cpu${i} ${user} 0 ${sys} ${idle} 0 0 0 0 0 0`);
  return [
    `cpu  ${user} 0 ${sys} ${idle} 0 0 0 0 0 0`,
    ...per,
    "intr 0",
    "ctxt 0",
    `btime ${Math.round(Date.now() / 1000 - process.uptime())}`,
    "processes 1",
    "procs_running 1",
    "procs_blocked 0",
    "softirq 0 0 0 0 0 0 0 0 0 0",
    "",
  ].join("\n");
}

function meminfo(kernel) {
  const { total, free } = kernel.space.capacity();
  const kb = (bytes) => Math.round(Number(bytes) / 1024);
  return [
    `MemTotal:       ${kb(total)} kB`,
    `MemFree:        ${kb(free)} kB`,
    `MemAvailable:   ${kb(free)} kB`,
    "Buffers:        0 kB",
    "Cached:         0 kB",
    "SwapCached:     0 kB",
    "Active:         0 kB",
    "Inactive:       0 kB",
    "SwapTotal:      0 kB",
    "SwapFree:       0 kB",
    "Dirty:          0 kB",
    "Writeback:      0 kB",
    "AnonPages:      0 kB",
    "Mapped:         0 kB",
    "Shmem:          0 kB",
    "Slab:           0 kB",
    "SReclaimable:   0 kB",
    "SUnreclaim:     0 kB",
    "PageTables:     0 kB",
    "CommitLimit:    " + kb(total) + " kB",
    "Committed_AS:   0 kB",
    "VmallocTotal:   0 kB",
    "VmallocUsed:    0 kB",
    "HugePages_Total: 0",
    "Hugepagesize:   2048 kB",
    "",
  ].join("\n");
}

/// The mount table, because a guest that asks how much room it has reads this first: `df`, `findmnt`
/// and `/etc/mtab` (a link here) all go through it. A guest has one filesystem, the root, and the
/// directories a kernel answers itself; the space behind the root is the host directory's, which is
/// what `statfs` answers and what `df` will print.
const MOUNTS = [
  ["/dev/root", "/", "ext2", "rw,relatime"],
  ["proc", "/proc", "proc", "rw,nosuid,nodev,noexec,relatime"],
  ["sysfs", "/sys", "sysfs", "rw,nosuid,nodev,noexec,relatime"],
  ["tmpfs", "/dev", "tmpfs", "rw,nosuid,relatime,size=65536k"],
  ["devpts", "/dev/pts", "devpts", "rw,nosuid,noexec,relatime,mode=620,ptmxmode=666"],
  ["tmpfs", "/dev/shm", "tmpfs", "rw,nosuid,nodev,relatime"],
];

function mounts() {
  return MOUNTS.map(([device, at, type, options]) => `${device} ${at} ${type} ${options} 0 0\n`).join("");
}

/// The same table in the longer form `findmnt` and libmount read when it is there, where the type
/// and the source follow a `-` rather than sitting in front.
function mountinfo() {
  return MOUNTS.map(([device, at, type, options], i) => {
    const parent = i === 0 ? 0 : 1;
    return `${i + 20} ${parent} 8:${i + 1} / ${at} ${options} - ${type} ${device} ${options}\n`;
  }).join("");
}

/// The counters `vmstat` reads: the pages paged in and out, the faults, and how many pages are
/// free. A guest has no swap and its faults are the page table's, so the ones that never move stay
/// zero and the free count is what the address space can still hand out.
function vmstat(kernel) {
  const { free } = kernel.space.capacity();
  return [
    `nr_free_pages ${Math.round(Number(free) / 4096)}`,
    "nr_inactive_anon 0",
    "nr_active_anon 0",
    "nr_inactive_file 0",
    "nr_active_file 0",
    "nr_unevictable 0",
    "nr_mlock 0",
    "nr_anon_pages 0",
    "nr_mapped 0",
    "nr_file_pages 0",
    "nr_dirty 0",
    "nr_writeback 0",
    "nr_slab_reclaimable 0",
    "nr_slab_unreclaimable 0",
    "nr_page_table_pages 0",
    "nr_kernel_stack 0",
    "nr_unstable 0",
    "nr_bounce 0",
    "nr_vmscan_write 0",
    "nr_writeback_temp 0",
    "nr_shmem 0",
    "numa_hit 0",
    "numa_miss 0",
    "numa_foreign 0",
    "numa_interleave 0",
    "numa_local 0",
    "numa_other 0",
    "pgpgin 0",
    "pgpgout 0",
    "pswpin 0",
    "pswpout 0",
    "pgalloc_dma 0",
    "pgalloc_normal 0",
    "pgfree 0",
    "pgactivate 0",
    "pgdeactivate 0",
    "pgfault 0",
    "pgmajfault 0",
    "pgrefill_dma 0",
    "pgrefill_normal 0",
    "pgsteal_dma 0",
    "pgsteal_normal 0",
    "pgscan_kswapd_dma 0",
    "pgscan_kswapd_normal 0",
    "pgscan_direct_dma 0",
    "pgscan_direct_normal 0",
    "pginodesteal 0",
    "slabs_scanned 0",
    "kswapd_steal 0",
    "kswapd_inodesteal 0",
    "pageoutrun 0",
    "allocstall 0",
    "pgrotated 0",
    "",
  ].join("\n");
}

const FILES = {
  "/stat": stat,
  "/statm": statm,
  "/status": status,
  "/mounts": mounts,
  "/mountinfo": mountinfo,
  "/cmdline": (kernel) => {
    const list = argv(kernel);
    return list.length ? `${list.join("\0")}\0` : "";
  },
  "/environ": (kernel) => {
    const list = envp(kernel);
    return list.length ? `${list.join("\0")}\0` : "";
  },
  "/maps": maps,
  "/smaps": smaps,
};

const MACHINE = {
  "/proc/cpuinfo": cpuinfo,
  "/proc/mountinfo": mountinfo,
  "/proc/mounts": mounts,
  "/proc/stat": statCPU,
  "/proc/vmstat": vmstat,
  "/proc/meminfo": meminfo,
  "/proc/uptime": () => `${process.uptime().toFixed(2)} ${Math.round(process.uptime() * 100)}.00\n`,
  "/proc/version": () => `Linux version ${RELEASE} (koinevm@localhost) (gcc (Debian 12.2.0-14) 12.2.0) ${VERSION} SMP\n`,
  "/proc/loadavg": (kernel) => `0.00 0.00 0.00 ${threads()}/${threads()} ${kernel.pid}\n`,
  "/proc/sys/kernel/ostype": () => "Linux\n",
  "/proc/sys/kernel/osrelease": () => `${RELEASE}\n`,
  "/proc/sys/kernel/hostname": () => `${SYSNODE}\n`,
  "/proc/sys/kernel/pid_max": () => "4194304\n",
  "/proc/sys/kernel/threads-max": () => "60000\n",
  "/proc/sys/vm/overcommit_memory": () => "0\n",
};

/// The contents of a file this machine synthesizes, or null for a name it does not have.
export function procFile(kernel, name) {
  const at = subject(kernel, name);
  if (at) {
    const make = FILES[at.rest];
    return make ? Buffer.from(make(at.kernel), "utf8") : null;
  }
  const make = MACHINE[name];
  return make ? Buffer.from(make(kernel), "utf8") : null;
}

/// Where one of the links a kernel keeps in `/proc` points, or null.
export function procLink(kernel, name) {
  const at = subject(kernel, name);
  if (!at) return null;
  const program = at.kernel.space.images[0]?.host;
  if (at.rest === "/exe") return program ? guestPath(at.kernel, program) : null;
  if (at.rest === "/cwd") return at.kernel.files?.cwd ?? "/";
  if (at.rest === "/root") return "/";
  return null;
}

const MACHINE_FILES = ["cpuinfo", "loadavg", "meminfo", "mountinfo", "mounts", "stat", "uptime", "version", "vmstat"];
const PROCESS_FILES = ["cmdline", "environ", "maps", "stat", "statm", "status"];
const PROCESS_LINKS = ["cwd", "exe", "root"];

/// The names in one of the directories `/proc` has, or null for a name that is not one. `dir` says
/// which of them are directories themselves, because a listing has to say so.
export function procEntries(kernel, name) {
  if (name === "/proc") {
    const out = MACHINE_FILES.map((n) => ({ name: n, dir: false }));
    out.push({ name: "self", dir: true }, { name: "sys", dir: true });
    for (const pid of kernel.pids?.() ?? []) out.push({ name: String(pid), dir: true });
    return out;
  }
  if (name === "/proc/sys") return [{ name: "kernel", dir: true }, { name: "vm", dir: true }];
  if (name.startsWith("/proc/sys/")) {
    const dir = `${name}/`;
    return Object.keys(MACHINE)
      .filter((n) => n.startsWith(dir) && !n.slice(dir.length).includes("/"))
      .map((n) => ({ name: n.slice(dir.length), dir: false }));
  }
  const at = subject(kernel, name);
  if (at) {
    if (at.rest === "") {
      return [
        ...PROCESS_FILES.map((n) => ({ name: n, dir: false })),
        ...PROCESS_LINKS.map((n) => ({ name: n, dir: false })),
        { name: "fd", dir: true },
      ];
    }
    if (at.rest === "/fd") {
      const files = at.kernel.files;
      if (!files) return [];
      return [...files.map.keys()].map((fd) => ({ name: String(fd), dir: false }));
    }
  }
  return null;
}
