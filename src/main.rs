mod decode;
mod elf;
mod emit;
mod ir;
mod wasm;

use std::io::Write;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("koinevm: {e}");
            ExitCode::FAILURE
        }
    }
}

fn usage() -> String {
    "usage: koinevm translate <elf> -o <out.wasm> [--bounds=check|trust] [--mem-limit=<size>] [--trace]\n       \
     [--trace-from=0xADDR] [--trace-to=0xADDR] [--argv=a,b | --arg=a --arg=b] [--env=k=v,...]\n       \
     [--rootfs=<dir>] [--interp=<elf>] [--interp-base=0xADDR]\n       \
     koinevm page      (a request per line on stdin, a module back on stdout)\n       \
     koinevm gaps <elf> [--rootfs=<dir>] [--tsv]\n       \
     koinevm decode <hex word>...\n       \
     koinevm dump <elf>".into()
}

/// The host path a guest's absolute path names, following the tree's own symbolic links the way its
/// kernel follows them: an absolute target restarts at the rootfs, because the guest's
/// `/etc/alternatives/awk` is a file this machine does not have at that path.
fn inside(root: &str, guest: &str) -> String {
    let mut queue: std::collections::VecDeque<String> =
        guest.split('/').filter(|c| !c.is_empty() && *c != ".").map(String::from).collect();
    let mut done: Vec<String> = Vec::new();
    let mut links = 0;
    while let Some(name) = queue.pop_front() {
        if name == ".." {
            done.pop();
            continue;
        }
        let mut at = root.to_string();
        for c in &done {
            at.push('/');
            at.push_str(c);
        }
        at.push('/');
        at.push_str(&name);
        let target = match std::fs::symlink_metadata(&at) {
            Ok(md) if md.file_type().is_symlink() => {
                std::fs::read_link(&at).ok().map(|t| t.to_string_lossy().into_owned())
            }
            _ => None,
        };
        match target {
            None => done.push(name),
            Some(target) => {
                links += 1;
                if links > 40 {
                    break;
                }
                if target.starts_with('/') {
                    done.clear();
                }
                for c in target.split('/').filter(|c| !c.is_empty() && *c != ".").rev() {
                    queue.push_front(c.to_string());
                }
            }
        }
    }
    let mut out = root.to_string();
    for c in &done {
        out.push('/');
        out.push_str(c);
    }
    out
}

/// A path that names a file in the tree the guest sees, as that file's host path.
fn under_root(root: Option<&String>, path: &str) -> String {
    match root {
        Some(root) => match path.strip_prefix(root.as_str()) {
            Some(rest) if rest.starts_with('/') => inside(root, rest),
            _ => path.to_string(),
        },
        None => path.to_string(),
    }
}

/// Parse an image and place it: `ET_EXEC` stays at its link addresses, `ET_DYN` lands at `base`.
fn load_image(path: &str, base: Option<u64>) -> Result<elf::Elf, String> {
    let image = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    let elf = elf::Elf::parse(image)?;
    let base = base.unwrap_or(if elf.etype == elf::ET_DYN { emit::IMAGE_BASE } else { elf.load_offset() });
    elf.relocated(base).map_err(|e| format!("{path}: {e}"))
}

/// Put the bytes a guest holds for one page into the image the translation reads from. The file
/// offset is the segment's, and the page is the one `at` falls on.
fn patch_page(image: &mut elf::Elf, at: u64, hex: &str) -> Result<(), String> {
    let page = at & !0xfff;
    let bytes = unhex(hex)?;
    for s in &image.segments {
        if page < s.vaddr || page >= s.end() {
            continue;
        }
        let off = s.file_offset + (page - s.vaddr);
        let len = bytes.len().min(image.image.len().saturating_sub(off as usize));
        if off as usize + len > image.image.len() || len == 0 {
            return Err(format!("page 0x{page:x} is not in the file"));
        }
        image.image[off as usize..off as usize + len].copy_from_slice(&bytes[..len]);
        return Ok(());
    }
    Err(format!("page 0x{page:x} is in no segment"))
}

/// A JSON string literal, with the escaping the messages in this program need.
fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// An image translated and placed, with the metadata the host runs it by.
struct Placed {
    output: emit::Output,
    meta: String,
    interp_entry: Option<u64>,
}

/// Translate one program (and the loader it asks for) into a module the host can instantiate.
fn place(
    path: &str,
    cfg: &emit::Config,
    argv: &[Vec<u8>],
    envp: &[Vec<u8>],
    rootfs: &Option<String>,
    interp_path: Option<&str>,
    interp_base: u64,
    cell_base: u64,
    map_top: u64,
) -> Result<Placed, String> {
    // The image the guest names, and the loader it asks for, as the files in the tree hold them:
    // `dpkg` runs programs through the alternatives links, which are the tree's own.
    let main_host = under_root(rootfs.as_ref(), path);
    let main = load_image(&main_host, None)?;
    let mut interp_host: Option<String> = None;
    let interp = match &main.interp {
        None => None,
        Some(want) => {
            let resolved = interp_path
                .map(|p| p.to_string())
                .or_else(|| rootfs.as_ref().map(|root| inside(root, want)));
            let resolved = resolved.ok_or_else(|| {
                format!("{path} wants {want} as its interpreter: pass a rootfs or an interpreter")
            })?;
            interp_host = Some(resolved.clone());
            Some(load_image(&resolved, Some(interp_base))?)
        }
    };
    let res = emit::translate(
        emit::Images { main: &main, interp: interp.as_ref() },
        cfg,
        argv,
        envp,
        cell_base,
        map_top,
    )?;
    // The images placed here, so the host can translate a page of one that a run reaches after the
    // scan is over: a jump table names code nothing in the image branches to.
    let images: Vec<String> = std::iter::once((main_host.clone(), &main))
        .chain(interp_host.zip(interp.as_ref()))
        .map(|(host, image)| {
            format!(
                "{{\"host\":{},\"base\":{},\"lo\":{},\"hi\":{}}}",
                json_str(&host),
                image.load_offset(),
                image.load_offset(),
                image.image_end()
            )
        })
        .collect();
    let meta = format!(
        concat!(
            "{{\"entry\":{},\"sp\":{},\"mem_pages\":{},\"code_lo\":{},\"code_hi\":{},",
            "\"pte_base\":{},\"table_base\":{},\"table_mask\":{},\"table_at\":{},\"table_live\":{},",
            "\"block_bits\":{},\"abi\":{},\"maps\":{},\"cells\":{},",
            "\"heap_base\":{},\"heap_limit\":{},\"mmap_base\":{},",
            "\"stack_floor\":{},\"stack_top\":{},\"bounds\":{},\"trace\":{},\"trace_loops\":{},",
            "\"pages\":[{}],\"links\":[{}],\"images\":[{}],\"track_slots\":{},\"slot_categories\":[{}]}}\n"
        ),
        res.entry,
        res.sp,
        res.mem_pages,
        res.code_lo,
        res.code_hi,
        res.map.pte_base,
        res.map.table_base,
        res.map.table_mask,
        emit::TABLE_AT,
        res.map.table_live,
        emit::BLOCK_BITS,
        emit::ABI,
        res.maps,
        res.cells,
        res.map.heap_base,
        res.map.heap_limit,
        res.map.mmap_base,
        res.map.stack_floor,
        res.map.stack_top,
        if cfg.bounds_check { 1 } else { 0 },
        if cfg.trace { 1 } else { 0 },
        if cfg.trace_loops { 1 } else { 0 },
        res.pages
            .iter()
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join(","),
        res.links
            .iter()
            .map(|(cell, target)| format!("[{cell},{target}]"))
            .collect::<Vec<_>>()
            .join(","),
        images.join(","),
        if cfg.track_slots { 1 } else { 0 },
        emit::CAT_NAMES
            .iter()
            .map(|n| format!("\"{n}\""))
            .collect::<Vec<_>>()
            .join(",")
    );
    Ok(Placed { interp_entry: interp.as_ref().map(|i| i.entry), output: res, meta })
}

/// A wasm page, which is the unit the address space is a count of.
const PAGE_BYTES: u64 = 1 << 16;

/// A memory limit: bytes, with an optional unit as `4GB` or `8GiB` writes it. A module declares its
/// memories in 64 KiB pages, so a limit that is not a whole number of them rounds up to the page
/// above, and all of the bytes asked for are addressable.
fn mem_pages_of(text: &str) -> Result<u32, String> {
    let bad = || {
        format!(
            "bad memory limit {text}: want bytes with an optional B, KB, KiB, MB, MiB, GB, GiB, TB or TiB"
        )
    };
    let end = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    let (n, unit) = text.split_at(end);
    let n: u128 = n.parse().map_err(|_| bad())?;
    let scale: u128 = match unit.to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "kb" => 1000,
        "kib" => 1 << 10,
        "mb" => 1000 * 1000,
        "mib" => 1 << 20,
        "gb" => 1000 * 1000 * 1000,
        "gib" => 1 << 30,
        "tb" => 1000 * 1000 * 1000 * 1000,
        "tib" => 1 << 40,
        _ => return Err(bad()),
    };
    let bytes = n.checked_mul(scale).ok_or_else(bad)?;
    let pages = bytes.div_ceil(PAGE_BYTES as u128);
    if pages == 0 {
        return Err(format!("memory limit {text} is no page at all"));
    }
    u32::try_from(pages).map_err(|_| format!("memory limit {text} is {pages} pages"))
}

/// Hex to bytes, for the arguments an image is translated with.
fn unhex(text: &str) -> Result<Vec<u8>, String> {
    if text == "-" {
        return Ok(Vec::new());
    }
    if text.len() % 2 != 0 {
        return Err(format!("odd hex length {text}"));
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    for i in (0..text.len()).step_by(2) {
        out.push(u8::from_str_radix(&text[i..i + 2], 16).map_err(|_| format!("bad hex {text}"))?);
    }
    Ok(out)
}

/// The hex arguments at `at` onward, with where the next field starts.
fn strings(req: &[&str], at: usize, n: usize) -> Result<(Vec<Vec<u8>>, usize), String> {
    let mut out = Vec::with_capacity(n);
    for k in 0..n {
        out.push(unhex(req.get(at + k).ok_or("short argument list")?)?);
    }
    Ok((out, at + n))
}

fn run(args: &[String]) -> Result<(), String> {
    let Some(cmd) = args.first() else { return Err(usage()) };
    match cmd.as_str() {
        "translate" => {
            let path = args.get(1).ok_or(usage())?;
            let mut out = None;
            let mut bounds_check = true;
            let mut allow_undefined = false;
            let mut trace = false;
            let mut trace_from = 0u64;
            let mut trace_to = u64::MAX;
            let mut trace_loops = false;
            let mut track_slots = false;
            let mut mem_pages = emit::DEFAULT_MEM_PAGES;
            let mut argv: Vec<Vec<u8>> = Vec::new();
            let mut envp: Vec<Vec<u8>> = Vec::new();
            let mut rootfs: Option<String> = None;
            let mut interp_path: Option<String> = None;
            let mut interp_base = emit::INTERP_BASE;
            let mut i = 2;
            while i < args.len() {
                let a = &args[i];
                if a == "-o" {
                    out = Some(args.get(i + 1).ok_or("missing path after -o")?.clone());
                    i += 2;
                } else if let Some(v) = a.strip_prefix("--mem-limit=") {
                    mem_pages = mem_pages_of(v)?;
                    i += 1;
                } else if a == "--trace" {
                    trace = true;
                    i += 1;
                } else if let Some(v) = a.strip_prefix("--trace-from=") {
                    trace_from = u64::from_str_radix(v.trim_start_matches("0x"), 16)
                        .map_err(|_| format!("bad address {v}"))?;
                    i += 1;
                } else if let Some(v) = a.strip_prefix("--trace-to=") {
                    trace_to = u64::from_str_radix(v.trim_start_matches("0x"), 16)
                        .map_err(|_| format!("bad address {v}"))?;
                    i += 1;
                } else if a == "--trace-loops" {
                    trace_loops = true;
                } else if a == "--track-slots" {
                    track_slots = true;
                    i += 1;
                } else if a == "--allow-undefined" {
                    allow_undefined = true;
                    i += 1;
                } else if let Some(v) = a.strip_prefix("--bounds=") {
                    bounds_check = match v {
                        "check" => true,
                        "trust" => false,
                        _ => return Err(format!("unknown bounds mode {v}")),
                    };
                    i += 1;
                } else if let Some(v) = a.strip_prefix("--argv=") {
                    argv = v.split(',').map(|s| s.as_bytes().to_vec()).collect();
                    i += 1;
                } else if let Some(v) = a.strip_prefix("--arg=") {
                    // One argument, verbatim: `--argv` splits on commas, and a shell program's `-c`
                    // string or an `openssl` subject holds them.
                    argv.push(v.as_bytes().to_vec());
                    i += 1;
                } else if let Some(v) = a.strip_prefix("--env=") {
                    envp = v.split(',').map(|s| s.as_bytes().to_vec()).collect();
                    i += 1;
                } else if let Some(v) = a.strip_prefix("--rootfs=") {
                    rootfs = Some(v.to_string());
                    i += 1;
                } else if let Some(v) = a.strip_prefix("--interp=") {
                    interp_path = Some(v.to_string());
                    i += 1;
                } else if let Some(v) = a.strip_prefix("--interp-base=") {
                    interp_base = u64::from_str_radix(v.trim_start_matches("0x"), 16)
                        .map_err(|_| format!("bad interp base {v}"))?;
                    i += 1;
                } else {
                    return Err(format!("unknown argument {a}"));
                }
            }
            let out_path = out.ok_or("missing -o <out.wasm>")?;
            let cfg = emit::Config {
                bounds_check,
                trace,
                trace_from,
                trace_to,
                trace_loops,
                mem_pages,
                allow_undefined,
                track_slots,
                lazy: true,
            };
            let started = std::time::Instant::now();
            let placed = place(
                path,
                &cfg,
                &argv,
                &envp,
                &rootfs,
                interp_path.as_deref(),
                interp_base,
                emit::LINK_BASE,
                emit::LINK_END,
            )?;
            let elapsed = started.elapsed();

            std::fs::write(&out_path, &placed.output.wasm).map_err(|e| format!("{out_path}: {e}"))?;
            let meta_path = format!("{out_path}.json");
            let mut f = std::fs::File::create(&meta_path).map_err(|e| e.to_string())?;
            f.write_all(placed.meta.as_bytes()).map_err(|e| e.to_string())?;

            let res = &placed.output;
            if cfg.lazy {
                println!(
                    "bootstrap in {:?}: {} bytes wasm ({} bytes guest), every page translated while it runs",
                    elapsed, res.stats.wasm_bytes, res.stats.guest_bytes
                );
            } else {
                println!(
                    "translated {} instructions of {} regions in {:?}: {} bytes wasm ({} bytes guest)",
                    res.stats.instructions, res.stats.regions, elapsed, res.stats.wasm_bytes,
                    res.stats.guest_bytes
                );
            }
            if let Some(entry) = placed.interp_entry {
                println!("  interpreter at 0x{:x}, entry 0x{entry:x}", placed.output.interp_base);
            }
            for (addr, why) in &res.unsupported {
                eprintln!("  unsupported at 0x{addr:x}: {why}");
            }
            Ok(())
        }
        "page" => {
            // Which pages a guest runs is only known while it runs, so the host asks for one page at
            // a time and gets a module that joins the image already running.
            //
            //   cfg bounds=check|trust trace=0|1 mem-pages=N rootfs=<dir>
            //   page <elf> <base-hex> <address-hex> <cell-base-hex> <map-top-hex> [page-bytes-hex]
            //   image <elf> <output> <cell-base-hex> <map-top-hex> <nargv> <hex>... <nenv> <hex>...
            //
            // A page answer is one JSON object on one line, with the module in hex. An image answer
            // is the whole program, which is what `execve` needs: it replaces the address space.
            let mut cfg = emit::Config {
                bounds_check: true,
                trace: false,
                trace_from: 0,
                trace_to: u64::MAX,
                trace_loops: false,
                mem_pages: emit::DEFAULT_MEM_PAGES,
                allow_undefined: true,
                track_slots: false,
                // An `image` request is what `execve` builds, so it is a bootstrap like the one the
                // run started from: a page request's own path does not read this.
                lazy: true,
            };
            let mut rootfs: Option<String> = None;
            // Decoding an image's text costs more than translating one page of it, so the sites
            // of every image asked about are kept.
            let mut cache: std::collections::HashMap<(String, u64), (elf::Elf, emit::Site)> =
                std::collections::HashMap::new();
            let stdin = std::io::stdin();
            let mut line = String::new();
            // `KOINEVM_TRANSLATOR_TIME=1` splits a page answer into the work and the write of it,
            // which is what says whether a miss is the translation or the pipe.
            let timing = std::env::var("KOINEVM_TRANSLATOR_TIME").is_ok();
            loop {
                line.clear();
                if stdin.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
                    return Ok(());
                }
                let started = std::time::Instant::now();
                let req: Vec<&str> = line.split_whitespace().collect();
                let mut reply = String::new();
                // A page answer names the module in a length and then writes its bytes, because hex
                // costs more than the translation of the page does.
                let mut binary: Vec<u8> = Vec::new();
                match req.first().copied() {
                    Some("cfg") => {
                        for a in &req[1..] {
                            if let Some(v) = a.strip_prefix("bounds=") {
                                cfg.bounds_check = v == "check";
                            } else if let Some(v) = a.strip_prefix("trace=") {
                                cfg.trace = v == "1";
                            } else if let Some(v) = a.strip_prefix("trace-loops=") {
                                cfg.trace_loops = v == "1";
                            } else if let Some(v) = a.strip_prefix("track-slots=") {
                                cfg.track_slots = v == "1";
                            } else if let Some(v) = a.strip_prefix("mem-pages=") {
                                cfg.mem_pages = v.parse().map_err(|_| format!("bad page count {v}"))?;
                            } else if let Some(v) = a.strip_prefix("rootfs=") {
                                rootfs = if v == "-" { None } else { Some(v.to_string()) };
                            }
                        }
                        reply.push_str("{\"ok\":true}");
                    }
                    Some("page") => {
                        let parsed = (|| -> Result<(String, Vec<u8>), String> {
                            let path = req.get(1).ok_or("page needs an image")?.to_string();
                            // The pcs this page has already been translated for: a region already
                            // starts at each one, in a module the host installed, so a translation
                            // stops there instead of emitting a second copy.
                            let done: Vec<u64> = req
                                .iter()
                                .filter_map(|a| a.strip_prefix("done="))
                                .flat_map(|list| list.split(','))
                                .filter(|a| !a.is_empty())
                                .filter_map(|a| u64::from_str_radix(a, 16).ok())
                                .collect();
                            let base = u64::from_str_radix(req.get(2).ok_or("page needs a base")?, 16)
                                .map_err(|_| "bad base")?;
                            let at = u64::from_str_radix(req.get(3).ok_or("page needs an address")?, 16)
                                .map_err(|_| "bad address")?;
                            let cell_base = u64::from_str_radix(
                                req.get(4).ok_or("page needs a link-cell base")?,
                                16,
                            )
                            .map_err(|_| "bad link-cell base")?;
                            let map_top =
                                u64::from_str_radix(req.get(5).ok_or("page needs a map top")?, 16)
                                    .map_err(|_| "bad map top")?;
                            // A page the guest has written to is translated from the bytes it
                            // holds now: the file says what the loader put there, and the guest has
                            // moved past that. Those bytes are not cached, because the next write
                            // to the page makes them wrong again.
                            if path == "-" {
                                // A page the guest wrote where no file is mapped, which is what a
                                // program's own JIT does: the address space owes it code translated
                                // from the bytes it left there, and there is nothing else to go on.
                                let bytes =
                                    unhex(req.get(6).ok_or("a page with no image needs bytes")?)?;
                                let site = emit::sites_of_code(at, &bytes);
                                let res = emit::translate_page(&site, at, &cfg, cell_base, map_top, &done)?;
                                let regions: Vec<String> = res
                                    .regions
                                    .iter()
                                    .map(|r| {
                                        let slots: Vec<String> = r
                                            .slots
                                            .iter()
                                            .map(|(i, a)| format!("[{i},{a}]"))
                                            .collect();
                                        format!(
                                            "{{\"entry\":{},\"slots\":[{}]}}",
                                            r.entry,
                                            slots.join(",")
                                        )
                                    })
                                    .collect();
                                let links: Vec<String> = res
                                    .links
                                    .iter()
                                    .map(|(cell, target)| format!("[{cell},{target}]"))
                                    .collect();
                                let gaps: Vec<String> = res
                                    .unsupported
                                    .iter()
                                    .map(|(a, why)| {
                                        let off = (a & 0xfff) as usize;
                                        let word = match bytes.get(off..off + 4) {
                                            Some(b) => u32::from_le_bytes(b.try_into().unwrap()),
                                            None => 0,
                                        };
                                        format!("[{a},\"{word:08x}\",{}]", json_str(why))
                                    })
                                    .collect();
                                let head = format!(
                                    "{{\"ok\":true,\"bytes\":{},\"maps\":{},\"cells\":{},\"regions\":[{}],\"links\":[{}],\"unsupported\":[{}]}}",
                                    res.wasm.len(),
                                    res.maps,
                                    res.cells,
                                    regions.join(","),
                                    links.join(","),
                                    gaps.join(",")
                                );
                                return Ok((head, res.wasm));
                            }
                            let mut fresh: Option<elf::Elf> = None;
                            // A `-` says the page is the image's own bytes, which is what a request
                            // that names no page bytes at all says as well.
                            if let Some(hex) = req.get(6).filter(|a| **a != "-") {
                                let mut image = load_image(&path, Some(base))?;
                                patch_page(&mut image, at, hex)?;
                                fresh = Some(image);
                            }
                            let (res, image) = match &fresh {
                                Some(image) => {
                                    let site = emit::sites(&[image]);
                                    (emit::translate_page(&site, at, &cfg, cell_base, map_top, &done)?, image)
                                }
                                None => {
                                    if !cache.contains_key(&(path.clone(), base)) {
                                        let t_prep = std::time::Instant::now();
                                        let image = load_image(&path, Some(base))?;
                                        let loaded = t_prep.elapsed().as_micros();
                                        let site = emit::sites(&[&image]);
                                        if timing {
                                            eprintln!(
                                                "xlat_prep load_us={loaded} sites_us={} {}",
                                                t_prep.elapsed().as_micros() - loaded,
                                                path
                                            );
                                        }
                                        cache.insert((path.clone(), base), (image, site));
                                    }
                                    let (image, site) = &cache[&(path.clone(), base)];
                                    (emit::translate_page(site, at, &cfg, cell_base, map_top, &done)?, image)
                                }
                            };
                            let t_head = std::time::Instant::now();
                            let regions: Vec<String> = res
                                .regions
                                .iter()
                                .map(|r| {
                                    let slots: Vec<String> = r
                                        .slots
                                        .iter()
                                        .map(|(i, a)| format!("[{i},{a}]"))
                                        .collect();
                                    format!("{{\"entry\":{},\"slots\":[{}]}}", r.entry, slots.join(","))
                                })
                                .collect();
                            let links: Vec<String> = res
                                .links
                                .iter()
                                .map(|(cell, target)| format!("[{cell},{target}]"))
                                .collect();
                            // A gap is an address in the address space, which is what the host has
                            // in hand: naming the file and the offset into it is its job.
                            let gaps: Vec<String> = res
                                .unsupported
                                .iter()
                                .map(|(a, why)| {
                                    let word = match image.vaddr_bytes(*a, 4) {
                                        Some(b) => u32::from_le_bytes(b.try_into().unwrap()),
                                        None => 0,
                                    };
                                    format!("[{a},\"{word:08x}\",{}]", json_str(why))
                                })
                                .collect();
                            let head = format!(
                                "{{\"ok\":true,\"bytes\":{},\"maps\":{},\"cells\":{},\"regions\":[{}],\"links\":[{}],\"unsupported\":[{}]}}",
                                res.wasm.len(),
                                res.maps,
                                res.cells,
                                regions.join(","),
                                links.join(","),
                                gaps.join(",")
                            );
                            if timing {
                                eprintln!(
                                    "xlat_head us={} regions={} links={} gaps={}",
                                    t_head.elapsed().as_micros(),
                                    regions.len(),
                                    links.len(),
                                    gaps.len()
                                );
                            }
                            Ok((head, res.wasm))
                        })();
                        match parsed {
                            Ok((head, wasm)) => {
                                reply.push_str(&head);
                                binary = wasm;
                            }
                            Err(e) => {
                                reply.push_str(&format!("{{\"ok\":false,\"error\":{}}}", json_str(&e)))
                            }
                        }
                    }
                    Some("image") => {
                        let parsed = (|| -> Result<String, String> {
                            let path = req.get(1).ok_or("image needs a program")?.to_string();
                            // The module goes to a file of the host's choosing: an image like `cc1`
                            // is a quarter of a gigabyte of wasm, and a line of hex that long does
                            // not fit in a JavaScript string.
                            let out = req.get(2).ok_or("image needs an output path")?;
                            let cell_base = u64::from_str_radix(
                                req.get(3).ok_or("image needs a link-cell base")?,
                                16,
                            )
                            .map_err(|_| "bad link-cell base")?;
                            let map_top =
                                u64::from_str_radix(req.get(4).ok_or("image needs a map top")?, 16)
                                    .map_err(|_| "bad map top")?;
                            let count = |at: usize, what: &str| -> Result<usize, String> {
                                req.get(at)
                                    .ok_or_else(|| format!("image needs {what} count"))?
                                    .parse()
                                    .map_err(|_| format!("bad {what} count"))
                            };
                            let nargv = count(5, "argument")?;
                            let (argv, at) = strings(&req, 6, nargv)?;
                            let nenv = count(at, "environment")?;
                            let (envp, _) = strings(&req, at + 1, nenv)?;
                            let placed = place(
                                &path, &cfg, &argv, &envp, &rootfs, None, emit::INTERP_BASE,
                                cell_base, map_top,
                            )?;
                            std::fs::write(out, &placed.output.wasm).map_err(|e| e.to_string())?;
                            Ok(format!("{{\"ok\":true,\"meta\":{}}}", placed.meta.trim_end()))
                        })();
                        match parsed {
                            Ok(text) => reply.push_str(&text),
                            Err(e) => {
                                reply.push_str(&format!("{{\"ok\":false,\"error\":{}}}", json_str(&e)))
                            }
                        }
                    }
                    _ => reply.push_str("{\"ok\":false,\"error\":\"bad request\"}"),
                }
                // The host may be gone: a reply that goes into a closed pipe ends this process
                // quietly, which is what a helper whose owner has exited should do.
                let work = started.elapsed();
                let mut out = std::io::stdout();
                let mut sent = out.write_all(reply.as_bytes()).is_ok() && out.write_all(b"\n").is_ok();
                if sent && !binary.is_empty() {
                    sent = out.write_all(&binary).is_ok();
                }
                if !sent || out.flush().is_err() {
                    return Ok(());
                }
                if timing {
                    eprintln!(
                        "xlat work_us={} send_us={}",
                        work.as_micros(),
                        started.elapsed().as_micros() - work.as_micros()
                    );
                }
            }
        }
        "gaps" => {
            // Translate what decodes and trap at what does not, then group the gaps by encoding: the
            // size of the work, not one instruction per attempt.
            let path = args.get(1).ok_or(usage())?;
            let mut rootfs: Option<String> = None;
            let mut interp_path: Option<String> = None;
            let mut interp_base = emit::INTERP_BASE;
            let mut tsv = false;
            for a in &args[2..] {
                if let Some(v) = a.strip_prefix("--rootfs=") {
                    rootfs = Some(v.to_string());
                } else if a == "--tsv" {
                    tsv = true;
                } else if let Some(v) = a.strip_prefix("--interp=") {
                    interp_path = Some(v.to_string());
                } else if let Some(v) = a.strip_prefix("--interp-base=") {
                    interp_base = u64::from_str_radix(v.trim_start_matches("0x"), 16)
                        .map_err(|_| format!("bad interp base {v}"))?;
                } else {
                    return Err(format!("unknown argument {a}"));
                }
            }
            let mut main = load_image(&under_root(rootfs.as_ref(), path), None)?;
            // A library has no entry point, and the sweep wants its refusals whether or not the
            // image is a program: the first word that decodes stands in for the entry, because
            // nothing here runs.
            if !main.instruction_ranges().iter().any(|&(lo, hi)| (lo..hi).contains(&main.entry)) {
                let stand_in = main.instruction_ranges().into_iter().find_map(|(lo, hi)| {
                    (lo..hi).step_by(4).find(|&a| {
                        main.vaddr_bytes(a, 4)
                            .is_some_and(|b| decode::decode(u32::from_le_bytes(b.try_into().unwrap()))
                                != decode::Insn::Undefined)
                    })
                });
                main.entry = stand_in.ok_or_else(|| format!("{path}: no code"))?;
            }
            let interp = match &main.interp {
                None => None,
                Some(want) => {
                    let resolved = interp_path.clone().or_else(|| {
                        rootfs.as_ref().map(|root| inside(root, want))
                    });
                    match resolved {
                        Some(p) => Some(load_image(&p, Some(interp_base))?),
                        None => None,
                    }
                }
            };
            let cfg = emit::Config {
                bounds_check: true,
                trace: false,
                trace_from: 0,
                trace_to: u64::MAX,
                trace_loops: false,
                mem_pages: emit::DEFAULT_MEM_PAGES,
                allow_undefined: true,
                track_slots: false,
                // `gaps` is the one whole-image pass there is: a refusal is what the emitter says
                // about a word, so the image has to go through it. Nothing runs the result.
                lazy: false,
            };
            let started = std::time::Instant::now();
            let res = emit::translate(
                emit::Images { main: &main, interp: interp.as_ref() },
                &cfg,
                &[],
                &[],
                emit::LINK_BASE,
                emit::LINK_END,
            )?;
            let images = [Some(&main), interp.as_ref()];
            // One row per (image, word, reason), so that a sweep can add paths up by encoding or by
            // what the translator said about it. The address is the image's own, because the file
            // is what names where the gap is: alongside it the load base means nothing.
            let mut rows: std::collections::BTreeMap<(u8, u32, String), (usize, u64)> =
                std::collections::BTreeMap::new();
            for (addr, why) in &res.unsupported {
                let found = images.iter().enumerate().find_map(|(i, image)| {
                    let image = image.as_ref()?;
                    let bytes = image.vaddr_bytes(*addr, 4)?;
                    Some((i as u8, u32::from_le_bytes(bytes.try_into().unwrap()), addr - image.bias))
                });
                let (which, word, at) = found.unwrap_or((0, 0, *addr));
                let e = rows.entry((which, word, why.clone())).or_insert((0, at));
                e.0 += 1;
            }
            let mut rows: Vec<(u8, u32, String, usize, u64)> = rows
                .into_iter()
                .map(|((which, w, why), (n, at))| (which, w, why, n, at))
                .collect();
            rows.sort_by(|a, b| b.3.cmp(&a.3).then(a.1.cmp(&b.1)));
            let encodings = {
                let mut words: Vec<u32> = rows.iter().map(|r| r.1).collect();
                words.dedup();
                words.len()
            };
            let tag = |which: u8| if which == 1 { "interp+" } else { "" };
            if tsv {
                for (which, word, why, n, at) in &rows {
                    println!(
                        "{word:08x}\t{n}\t{at:x}\t{why}\t{:?}\t{}",
                        decode::decode(*word),
                        tag(*which)
                    );
                }
                return Ok(());
            }
            println!(
                "{} instructions translated, {} refusals of {} encodings, {:?}",
                res.stats.instructions,
                res.unsupported.len(),
                encodings,
                started.elapsed()
            );
            for (which, word, why, n, at) in &rows {
                println!(
                    "  {n:5}  {word:08x}  {:<44} {}{:08x}  {why}",
                    format!("{:?}", decode::decode(*word)),
                    tag(*which),
                    at
                );
            }
            Ok(())
        }
        "decode" => {
            // What a word is, for the words a gap log names: `koinevm decode 5e104020`.
            for hex in &args[1..] {
                let w = u32::from_str_radix(hex.trim_start_matches("0x"), 16)
                    .map_err(|_| format!("bad word {hex}"))?;
                println!("{w:08x}  {:?}", decode::decode(w));
            }
            Ok(())
        }
        "dump" => {
            let path = args.get(1).ok_or(usage())?;
            let image = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
            let elf = elf::Elf::parse(image)?;
            for (lo, hi) in elf.instruction_ranges() {
                let mut a = lo;
                while a + 4 <= hi {
                    let Some(w) = elf.vaddr_bytes(a, 4) else { break };
                    let raw = u32::from_le_bytes(w.try_into().unwrap());
                    println!("0x{a:x}  {raw:08x}  {:?}", decode::decode(raw));
                    a += 4;
                }
            }
            Ok(())
        }
        "-h" | "--help" => {
            println!("{}", usage());
            Ok(())
        }
        other => Err(format!("unknown command {other}\n{}", usage())),
    }
}
