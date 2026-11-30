//! Instructions of the console's CPU (Zen 2) that a PC's may lack, past those `crash.rs` emulates
//! at every fault (`emulate_amd_only`), and the stub memory and jumps that `lod_scale` and
//! `write_sites` build on ([`near`], [`jump`]).
//!
//! This file is an original implementation, written for VIctory from the vendors' manuals: the
//! AMD64 Architecture Programmer's Manual (APM; vol. 2, System Programming, and vol. 3,
//! General-Purpose and System Instructions) and the Intel 64 and IA-32 Architectures Software
//! Developer's Manual (SDM; vol. 2, Instruction Set Reference, and vol. 3, System Programming
//! Guide).
//!
//! At an illegal-instruction fault, ahead of `crash.rs` ([`emulate`]):
//! - `monitorx` and `mwaitx` are overwritten in place, at their first fault, with instructions that
//!   do nothing architecturally (not with `VICTORY_PATCH_WAITS=0`: then `crash.rs` emulates them
//!   at every fault);
//! - a `clzero` in one of the two loops `crash.rs::clzero` describes becomes, at its first fault, a
//!   jump to a stub that zeroes the line with ordinary stores (not with `VICTORY_PATCH_CLZERO=0`);
//! - `rdpid` is emulated (without the lock the rest takes);
//! - a fault at a site patched meanwhile goes on with the new bytes.

use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex, PoisonError};
use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, FlushInstructionCache};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_FREE, MEM_RELEASE, MEM_RESERVE, MEMORY_BASIC_INFORMATION,
    PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree, VirtualProtect, VirtualQuery,
};
use windows_sys::Win32::System::Threading::{FlushProcessWriteBuffers, GetCurrentProcess};

/// The bytes of a block from [`near`].
pub(crate) const STUBS_LEN: usize = 0x10000;
/// Windows reserves address space in steps of 64 KiB.
const GRANULARITY: usize = 0x10000;
/// How far a block from [`near`] lies from its address at most: half of what `jmp rel32` reaches,
/// so that code there reaches the title's data around the address too.
const REACH: usize = 0x4000_0000;

/// `jmp rel32` (`E9 cd`, SDM vol. 2 "JMP") placed at `from` that lands on `to`; `None` if the
/// displacement, from the instruction's end, does not fit in 32 bits.
pub(crate) fn jump(from: usize, to: usize) -> Option<[u8; 5]> {
    let [a, b, c, d] = i32::try_from(to as i128 - from as i128 - 5).ok()?.to_le_bytes();
    Some([0xe9, a, b, c, d])
}

/// A fresh block of [`STUBS_LEN`] bytes, committed, readable, writable and executable, all of it
/// within [`REACH`] of `at`: the nearest free one, below or above.
pub(crate) fn near(at: usize) -> Option<usize> {
    // Never address 0, where VirtualAlloc would choose a place of its own.
    let low = at.saturating_sub(REACH).max(GRANULARITY);
    let high = at.saturating_add(REACH);
    let aligned = at & !(GRANULARITY - 1);
    let mut below = aligned.checked_sub(STUBS_LEN).and_then(|s| free(s, false, low, high));
    let mut above = aligned.checked_add(GRANULARITY).and_then(|s| free(s, true, low, high));
    loop {
        let (start, up) = match (below, above) {
            (Some(b), Some(a)) if a + STUBS_LEN - at < at - b => (a, true),
            (Some(b), _) => (b, false),
            (None, Some(a)) => (a, true),
            (None, None) => return None,
        };
        // SAFETY: reserves and commits address space that was free; nothing else is touched.
        let block = unsafe {
            VirtualAlloc(
                start as *const _,
                STUBS_LEN,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_EXECUTE_READWRITE,
            )
        };
        if block as usize == start {
            return Some(start);
        }
        if !block.is_null() {
            // SAFETY: what VirtualAlloc just gave us, elsewhere than asked; nothing uses it.
            unsafe { VirtualFree(block, 0, MEM_RELEASE) };
        }
        // Taken meanwhile: look past it.
        if up {
            above = start.checked_add(GRANULARITY).and_then(|s| free(s, true, low, high));
        } else {
            below = start.checked_sub(GRANULARITY).and_then(|s| free(s, false, low, high));
        }
    }
}

/// The first aligned [`STUBS_LEN`] bytes of free address space at `start` or beyond it, going up
/// or down, inside `low..high`.
fn free(mut start: usize, up: bool, low: usize, high: usize) -> Option<usize> {
    while start >= low && start.checked_add(STUBS_LEN)? <= high {
        let info = query(start)?;
        let end = info.BaseAddress as usize + info.RegionSize;
        let is_free = info.State == MEM_FREE;
        if is_free && end >= start + STUBS_LEN {
            return Some(start);
        }
        start = if up {
            end.checked_next_multiple_of(GRANULARITY)?
        } else if is_free {
            start.checked_sub(GRANULARITY)?
        } else {
            (info.AllocationBase as usize & !(GRANULARITY - 1)).checked_sub(GRANULARITY)?
        };
    }
    None
}

/// What `VirtualQuery` says of the run of pages alike that holds `at`.
fn query(at: usize) -> Option<MEMORY_BASIC_INFORMATION> {
    // SAFETY: a zeroed MEMORY_BASIC_INFORMATION is valid; the call reads the address space's
    // bookkeeping only.
    unsafe {
        let mut info: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
        (VirtualQuery(at as *const _, &mut info, size_of_val(&info)) != 0).then_some(info)
    }
}

/// What [`decode`] recognises.
#[derive(Debug, PartialEq)]
enum Insn {
    /// `monitorx` or `mwaitx`, and the three bytes that take its place.
    Wait(&'static str, [u8; 3]),
    /// A `clzero` in one of the loops of `crash.rs::clzero`, and the instruction after it.
    Clzero(Vec<u8>),
    /// `rdpid` into the register numbered, and the instruction's length.
    Rdpid(u8, usize),
}

impl Insn {
    fn name(&self) -> &'static str {
        match self {
            Insn::Wait(name, _) => name,
            Insn::Clzero(_) => "clzero loop",
            Insn::Rdpid(..) => "rdpid",
        }
    }
}

/// For `monitorx`: `NOP DWORD ptr [EAX]` (`0F 1F /0`, ModRM 00 000 000), the three-byte form in
/// the SDM's "Recommended Multi-Byte Sequence of NOP Instruction" (vol. 2, "NOP").
const NOP3: [u8; 3] = [0x0f, 0x1f, 0x00];
/// For `mwaitx`, which titles spin around: `PAUSE` (`F3 90`, the spin-wait hint, SDM vol. 2
/// "PAUSE"), then `NOP` (`90`).
const PAUSE_NOP: [u8; 3] = [0xf3, 0x90, 0x90];

/// The instruction at `page[at]` if it is one of this module's. `page` is the page the instruction
/// is in, as nothing past it may be mapped: what does not fit in it is not recognised (a wait or
/// an `rdpid` across the page's end is found in what [`head`] reads).
fn decode(page: &[u8], at: usize) -> Option<Insn> {
    let code = page.get(at..)?;
    match code {
        // MONITORX and MWAITX (APM vol. 3), only without prefixes.
        [0x0f, 0x01, 0xfa, ..] => return Some(Insn::Wait("monitorx", NOP3)),
        [0x0f, 0x01, 0xfb, ..] => return Some(Insn::Wait("mwaitx", PAUSE_NOP)),
        // RDPID r64 (SDM vol. 2, APM vol. 3): F3 [REX] 0F C7 /7, ModRM.mod 11, the register in
        // ModRM.rm, REX.B its high bit.
        [0xf3, rest @ ..] => {
            let (rex, len, rest) = match rest {
                [rex @ 0x40..=0x4f, rest @ ..] => (*rex, 5, rest),
                _ => (0, 4, rest),
            };
            return match rest {
                [0x0f, 0xc7, modrm, ..] if modrm & 0xf8 == 0xf8 => {
                    Some(Insn::Rdpid(modrm & 7 | (rex & 1) << 3, len))
                }
                _ => None,
            };
        }
        _ => {}
    }
    // The loops are recognised as `crash.rs::clzero` does, so that it finishes any loop this
    // module does not patch in one exception, and no thread is left inside the patched bytes.
    // Loop A, from the clzero: clzero; add rax, 0x40 (REX.W 83 /0 ib); cmp rax, b; jb -12.
    if let Some(&[0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40, c0, c1, c2, 0x72, 0xf4]) =
        code.get(..12)
        && let Some((0, b)) = crate::crash::compare_registers(&[c0, c1, c2])
        && b != 0
    {
        return Some(Insn::Clzero(vec![0x48, 0x83, 0xc0, 0x40]));
    }
    // Loop B, from 7 bytes before the clzero: mov rax, a (REX.W 89 /r); add a, 0x40; clzero;
    // cmp a, b; jb -15.
    let &[
        mov_rex @ (0x48 | 0x4c),
        0x89,
        mov,
        add_rex @ (0x48 | 0x49),
        0x83,
        add,
        0x40,
        0x0f,
        0x01,
        0xfc,
        c0,
        c1,
        c2,
        0x72,
        0xf1,
    ] = page.get(at.checked_sub(7)?..at + 8)?
    else {
        return None;
    };
    let (a, b) = crate::crash::compare_registers(&[c0, c1, c2])?;
    // mov: ModRM.mod 11 and rm 000 (into rax), the source in reg (and REX.R); add: ModRM.mod 11
    // and reg 000 (/0), the register in rm (and REX.B).
    let moved = ((mov >> 3) & 7) | (mov_rex & 4) << 1;
    let added = (add & 7) | (add_rex & 1) << 3;
    (mov & 0xc7 == 0xc0 && add & 0xf8 == 0xc0 && moved == a && added == a && a != 0 && b != 0)
        .then(|| Insn::Clzero(vec![c0, c1, c2]))
}

/// The first 5 bytes at `at`, where an instruction faulted as illegal. Past the end of its page
/// only when the bytes in the page are [`cut_short`]: the CPU cannot have found such an
/// instruction illegal before it fetched more of it, so the next page is mapped and readable too.
/// Otherwise the bytes past the page are `int3` (CC).
///
/// # Safety
/// An instruction at `at` faulted as illegal.
unsafe fn head(at: usize) -> [u8; 5] {
    let mut head = [0xcc; 5];
    let in_page = (0x1000 - (at & 0xfff)).min(5);
    // SAFETY: (both) inside `at`'s page, which the CPU fetched the instruction from, or on into
    // the next page, which it fetched from (above). Volatile: another thread may be patching
    // the bytes (see `patch`).
    let read = |head: &mut [u8]| {
        for (i, byte) in head.iter_mut().enumerate() {
            *byte = unsafe { ((at + i) as *const u8).read_volatile() };
        }
    };
    read(&mut head[..in_page]);
    if cut_short(&head[..in_page]) {
        read(&mut head);
    }
    head
}

/// Whether `tail`, the last bytes of a page, is the start of a wait (`0F 01 FA`/`FB`) or of an
/// `rdpid` (`F3 [REX] 0F C7 /7`) that goes on into the next page. Every such start is not yet an
/// instruction of its own.
fn cut_short(tail: &[u8]) -> bool {
    match tail {
        [0xf3, 0x40..=0x4f, rest @ ..] | [0xf3, rest @ ..] => [0x0f, 0xc7].starts_with(rest),
        _ => !tail.is_empty() && [0x0f, 0x01].starts_with(tail),
    }
}

// ponytail: one global lock for the sites; finer locking if contention ever shows.
/// Sites patched (true; recorded before the lock is released, so before any thread can look) or
/// whose patch failed (false), each tried once.
static SITES: Mutex<BTreeMap<usize, bool>> = Mutex::new(BTreeMap::new());

static PATCH_WAITS: LazyLock<bool> = LazyLock::new(|| switch("VICTORY_PATCH_WAITS"));
static PATCH_CLZERO: LazyLock<bool> = LazyLock::new(|| switch("VICTORY_PATCH_CLZERO"));

/// A switch: on unless set to exactly `0`.
fn switch(name: &str) -> bool {
    std::env::var_os(name).is_none_or(|v| v != "0")
}

/// For `crash.rs`'s handler, at every illegal-instruction fault: -1 (`EXCEPTION_CONTINUE_EXECUTION`)
/// when this module handled it, 0 when `crash.rs` must go on. Never panics.
///
/// # Safety
/// `context` is the state of a thread that faulted with an illegal instruction at its `Rip`.
pub(crate) unsafe fn emulate(context: &mut CONTEXT) -> i32 {
    let at = context.Rip as usize;
    // SAFETY: by the caller.
    let head = unsafe { head(at) };
    // RDPID without the lock: it keeps no state and is never patched, it runs in hot per-CPU
    // code, and were RDTSCP to fault, this thread would come back here. No state a patched
    // site's bytes go through (old, `06` guard, new: `0F 1F 00`, `F3 90 90`, `E9 cd`) starts
    // `F3 [REX] 0F C7`, so none is taken for one.
    let (result, _kind) = if let Some(Insn::Rdpid(reg, len)) = decode(&head, 0) {
        // RDTSCP's aux is IA32_TSC_AUX, the MSR RDPID reads; zero-extended in 64-bit mode.
        let mut aux = 0;
        // SAFETY: writes `aux` only.
        unsafe { std::arch::x86_64::__rdtscp(&mut aux) };
        *crate::crash::gpr(context, reg) = u64::from(aux);
        context.Rip += len as u64;
        (-1, Some("rdpid"))
    } else {
        // SAFETY: by the caller.
        unsafe { handle(at) }
    };
    // (`_kind`: counted in diagnostics builds.)
    #[cfg(feature = "diagnostics")]
    count(at, _kind.ok_or([head[0], head[1], head[2]]));
    result
}

/// [`emulate`] for the rest, under the lock: the result, and the kind of instruction found.
///
/// # Safety
/// As [`emulate`]'s, for the instruction at `at`.
unsafe fn handle(at: usize) -> (i32, Option<&'static str>) {
    let mut sites = SITES.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(&done) = sites.get(&at) {
        // Patched, perhaps while this thread faulted on the old bytes or the guard: it runs the
        // new ones now. A failed site is `crash.rs`'s to emulate, from then on.
        return (if done { -1 } else { 0 }, None);
    }
    // SAFETY: the CPU fetched the faulting instruction from this page, so it is mapped and
    // readable; code in it changes only under this lock, which is held.
    let page = unsafe { std::slice::from_raw_parts((at & !0xfff) as *const u8, 0x1000) };
    // `head` has a wait across the end of the page too. SAFETY: by the caller.
    let insn = decode(page, at & 0xfff).or_else(|| decode(&unsafe { head(at) }, 0));
    let kind = insn.as_ref().map(Insn::name);
    let new = match &insn {
        Some(Insn::Wait(_, new)) if *PATCH_WAITS => Some(new.to_vec()),
        Some(Insn::Clzero(next)) if *PATCH_CLZERO => {
            clzero_stub(at, next).and_then(|stub| jump(at, stub)).map(Vec::from)
        }
        _ => return (0, kind),
    };
    // SAFETY: `at` is the instruction `decode` found (for a clzero, the 5 bytes over it and the
    // next instruction, which no thread can be inside: `crash.rs` runs a loop it recognises
    // whole, in one exception).
    let done = new.is_some_and(|new| unsafe { patch(at, &new) });
    // No other thread looks at `sites` before the lock is released, so recording the site now is
    // recording it before the first write.
    sites.insert(at, done);
    drop(sites);
    let (site, kind_name) = (crate::crash::locate(at), kind.unwrap_or_default());
    if done {
        tracing::info!(site = %site, kind = kind_name, "console instruction patched in place");
    } else {
        tracing::warn!(site = %site, kind = kind_name, "console instruction not patched; emulated at each fault");
    }
    (if done { -1 } else { 0 }, kind)
}

/// Faults since the last report, by address and kind (or first three bytes), and when that
/// report was.
#[cfg(feature = "diagnostics")]
type Faults = BTreeMap<(usize, Result<&'static str, [u8; 3]>), u64>;
#[cfg(feature = "diagnostics")]
static FAULTS: Mutex<(Option<std::time::Instant>, Faults)> = Mutex::new((None, BTreeMap::new()));

/// Counts a fault at `at`; at most once a second, logs the counts and starts again.
#[cfg(feature = "diagnostics")]
fn count(at: usize, kind: Result<&'static str, [u8; 3]>) {
    let report = {
        let mut faults = FAULTS.lock().unwrap_or_else(PoisonError::into_inner);
        let (since, counts) = &mut *faults;
        *counts.entry((at, kind)).or_default() += 1;
        let now = std::time::Instant::now();
        let first = *since.get_or_insert(now);
        (now.duration_since(first).as_secs() >= 1).then(|| {
            *since = Some(now);
            std::mem::take(counts)
        })
    };
    let Some(report) = report else { return };
    let list: Vec<String> = report
        .iter()
        .map(|((at, kind), n)| match kind {
            Ok(name) => format!("{n} {name} at {}", crate::crash::locate(*at)),
            Err([a, b, c]) => {
                format!("{n} {a:02x} {b:02x} {c:02x} at {}", crate::crash::locate(*at))
            }
        })
        .collect();
    tracing::info!("console instructions faulted since the last report: {}", list.join(", "));
}

/// A stub for the `clzero` at `at`, in a block of its own: the 64-byte line at `rax & !63` zeroed
/// with ordinary stores (CLZERO, APM vol. 3; the address is rAX), `next` (the loop's instruction
/// after the clzero, not RIP-relative, so copied as is), then a jump back past `next`. General
/// registers are left as they were; flags change, but `next` writes all six status flags.
fn clzero_stub(at: usize, next: &[u8]) -> Option<usize> {
    // ponytail: one 64 KiB block per site; share blocks if a title ever has many sites.
    let stub = near(at)?;
    // Encodings from SDM vol. 2 / APM vol. 3. Windows x64 has no red zone, so the two registers
    // kept go 64 bytes below rsp: a line holding them would lie wholly below the title's rsp,
    // where nothing of its own can be (Windows may overwrite memory there at any time).
    let mut code = vec![
        0x48, 0x8d, 0x64, 0x24, 0xc0, // lea rsp, [rsp-0x40]: REX.W 8D /r, ModRM 01 100 100, SIB 00 100 100, disp8
        0x51, // push rcx (50+rd)
        0x52, // push rdx
        0x48, 0x89, 0xc1, // mov rcx, rax: REX.W 89 /r, ModRM 11 000 001
        0x48, 0x83, 0xe1, 0xc0, // and rcx, -0x40: REX.W 83 /4 ib, ModRM 11 100 001
        0x31, 0xd2, // xor edx, edx: 31 /r, ModRM 11 010 010
        0x48, 0x89, 0x11, // mov [rcx], rdx: REX.W 89 /r, ModRM 00 010 001
    ];
    for k in 1..8 {
        code.extend([0x48, 0x89, 0x51, 8 * k]); // mov [rcx+8k], rdx: ModRM 01 010 001, disp8
    }
    code.extend([0x5a, 0x59]); // pop rdx; pop rcx (58+rd)
    code.extend([0x48, 0x8d, 0x64, 0x24, 0x40]); // lea rsp, [rsp+0x40]
    code.extend(next);
    code.extend(jump(stub + code.len(), at + 3 + next.len())?);
    // SAFETY: our fresh block, which nothing runs yet.
    unsafe {
        std::ptr::copy_nonoverlapping(code.as_ptr(), stub as *mut u8, code.len());
        FlushInstructionCache(GetCurrentProcess(), stub as *const _, code.len());
    }
    Some(stub)
}

/// Writes `new` over the instruction at `at` while other threads may run it; whether it could
/// (nothing is written if not). The cross-modifying-code pattern of SDM vol. 3 ("Handling Self-
/// and Cross-Modifying Code"), with a guard that faults in place of a breakpoint: the first byte
/// becomes `06` (PUSH ES, invalid in 64-bit mode in the opcode maps of SDM vol. 2 and APM vol. 3,
/// so it faults whatever follows); then the other bytes; then the new first byte. After each
/// step `FlushProcessWriteBuffers` interrupts every core running a thread of the process, and the
/// return from the interrupt serialises it. Another core sees the old instruction, the guard (a
/// fault at `at`, which [`emulate`] resumes) or the new instruction.
///
/// # Safety
/// `at..at + new.len()` is one instruction (or, for a clzero, the bytes no thread can be inside),
/// mapped, and its site is recorded in [`SITES`] before their lock is released.
unsafe fn patch(at: usize, new: &[u8]) -> bool {
    let Some((&first, rest)) = new.split_first() else {
        return false;
    };
    // The bytes (a wait may cross into the next page) are to be in one run of pages alike, whose
    // one protection is put back over them all.
    if query(at).is_none_or(|info| info.BaseAddress as usize + info.RegionSize < at + new.len()) {
        return false;
    }
    let code = at as *mut u8;
    let mut old = 0;
    // SAFETY: the caller's bytes, made writable for this and put back.
    unsafe {
        if VirtualProtect(code.cast(), new.len(), PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return false;
        }
        code.write_volatile(0x06);
        FlushProcessWriteBuffers();
        for (i, &byte) in rest.iter().enumerate() {
            code.add(1 + i).write_volatile(byte);
        }
        FlushProcessWriteBuffers();
        code.write_volatile(first);
        FlushProcessWriteBuffers();
        VirtualProtect(code.cast(), new.len(), old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), code.cast(), new.len());
    }
    true
}

#[cfg(test)]
mod tests {
    //! Test vectors assembled by hand from the encodings in SDM vol. 2 and APM vol. 3. ModRM is
    //! written mod reg rm; register numbers: rax 0, rcx 1, rdx 2, rbx 3, rsp 4, rbp 5, rsi 6,
    //! rdi 7, r8-r15 8-15 (the high bit in REX.R for reg, REX.B for rm).
    use super::*;
    use crate::crash::gpr;
    use std::arch::x86_64::{__cpuid, __cpuid_count, __rdtscp};

    /// A page of `int3` (CC) with `code` at `offset`.
    fn page_with(code: &[u8], offset: usize) -> Vec<u8> {
        let mut page = vec![0xcc; 0x1000];
        page[offset..offset + code.len()].copy_from_slice(code);
        page
    }

    fn decode_at(code: &[u8], offset: usize, at: usize) -> Option<Insn> {
        decode(&page_with(code, offset), offset + at)
    }

    #[test]
    fn jumps() {
        // E9, then `to - (from + 5)` little-endian: 0x2000 - 0x1005 = 0xffb.
        assert_eq!(jump(0x1000, 0x2000), Some([0xe9, 0xfb, 0x0f, 0, 0]));
        // Backward: 0x1000 - 0x2005 = -0x1005 = 0xffff_effb.
        assert_eq!(jump(0x2000, 0x1000), Some([0xe9, 0xfb, 0xef, 0xff, 0xff]));
        // The limits of the displacement, and one past each.
        let from = 0x1_0000_0000;
        assert_eq!(jump(from, from + 5 + 0x7fff_ffff), Some([0xe9, 0xff, 0xff, 0xff, 0x7f]));
        assert_eq!(jump(from, from + 5 + 0x8000_0000), None);
        assert_eq!(jump(from, from + 5 - 0x8000_0000), Some([0xe9, 0, 0, 0, 0x80]));
        assert_eq!(jump(from, from + 4 - 0x8000_0000), None);
        // Far out of range, both ways, without overflowing.
        assert_eq!(jump(0x1000, usize::MAX), None);
        assert_eq!(jump(usize::MAX - 4, 0), None);
    }

    #[test]
    fn near_blocks_are_in_reach_writable_executable_and_apart() {
        let at = near_blocks_are_in_reach_writable_executable_and_apart as *const () as usize;
        let blocks = [near(at).expect("a block"), near(at).expect("another block")];
        for block in blocks {
            assert_eq!(block % GRANULARITY, 0);
            assert!(block.abs_diff(at) <= REACH && (block + STUBS_LEN).abs_diff(at) <= REACH);
            assert!(jump(at, block).is_some() && jump(block + STUBS_LEN - 5, at).is_some());
            // mov eax, 7 (B8+rd id); ret (C3), at both ends of the block, run.
            for f in [block, block + STUBS_LEN - 6] {
                // SAFETY: our block, writable and executable; the code returns a constant.
                unsafe {
                    std::ptr::copy_nonoverlapping([0xb8, 7, 0, 0, 0, 0xc3].as_ptr(), f as *mut u8, 6);
                    let f = std::mem::transmute::<usize, extern "system" fn() -> u32>(f);
                    assert_eq!(f(), 7);
                }
            }
        }
        let [a, b] = blocks;
        assert!(a + STUBS_LEN <= b || b + STUBS_LEN <= a, "{a:#x} {b:#x}");
    }

    #[test]
    fn waits_and_rdpid_are_decoded() {
        let page = |code: &[u8]| decode_at(code, 0x800, 0);
        assert_eq!(page(&[0x0f, 0x01, 0xfa]), Some(Insn::Wait("monitorx", NOP3)));
        assert_eq!(page(&[0x0f, 0x01, 0xfb]), Some(Insn::Wait("mwaitx", PAUSE_NOP)));
        // With a prefix (66, F3, F2, CS 2E, address size 67, REX 41): not patched.
        for prefix in [0x66, 0xf3, 0xf2, 0x2e, 0x67, 0x41] {
            assert_eq!(page(&[prefix, 0x0f, 0x01, 0xfa]), None, "{prefix:02x}");
            assert_eq!(page(&[prefix, 0x0f, 0x01, 0xfb]), None, "{prefix:02x}");
        }
        // Cut off by the end of the page.
        assert_eq!(decode_at(&[0x0f, 0x01], 0xffe, 0), None);
        // rdpid r: F3 0F C7, ModRM 11 111 r; r8-r15 with REX.B (41).
        for r in 0..16u8 {
            let modrm = 0xf8 | (r & 7);
            let code = if r < 8 { vec![0xf3, 0x0f, 0xc7, modrm] } else { vec![0xf3, 0x41, 0x0f, 0xc7, modrm] };
            assert_eq!(page(&code), Some(Insn::Rdpid(r, code.len())), "r{r}");
        }
        // REX without B (48: W) names the low register.
        assert_eq!(page(&[0xf3, 0x48, 0x0f, 0xc7, 0xfb]), Some(Insn::Rdpid(3, 5)));
        // A memory operand (ModRM 00 111 000, [rax]), /6 (ModRM 11 110 000), no F3 (rdseed).
        assert_eq!(page(&[0xf3, 0x0f, 0xc7, 0x38]), None);
        assert_eq!(page(&[0xf3, 0x0f, 0xc7, 0xf0]), None);
        assert_eq!(page(&[0x0f, 0xc7, 0xf8]), None);
        // ud2, rdpru, rdtscp, a clzero outside a loop, and the bytes the waits become.
        for code in [
            &[0x0f, 0x0b][..],
            &[0x0f, 0x01, 0xfd],
            &[0x0f, 0x01, 0xf9],
            &[0x0f, 0x01, 0xfc],
            &NOP3,
            &PAUSE_NOP,
        ] {
            assert_eq!(page(code), None, "{code:02x?}");
        }
        // Every state a patched site goes through, as `emulate` reads it before any lock: the
        // guard over each old instruction, then over the new bytes (06 1F 00, 06 90 90, 06 cd),
        // and the new bytes (a jmp rel32 E9 cd too): none is an rdpid, nor anything else.
        for head in [
            [0x06, 0x01, 0xfa, 0xcc, 0xcc],
            [0x06, 0x01, 0xfb, 0xcc, 0xcc],
            [0x06, 0x01, 0xfc, 0x48, 0x83],
            [0x06, 0x1f, 0x00, 0xcc, 0xcc],
            [0x06, 0x90, 0x90, 0xcc, 0xcc],
            [0x06, 0xf3, 0x0f, 0xc7, 0xf8],
            [0xe9, 0xf3, 0x0f, 0xc7, 0xf8],
            [0xf3, 0x90, 0x90, 0x0f, 0xc7],
        ] {
            assert_eq!(decode(&head, 0), None, "{head:02x?}");
        }
    }

    #[test]
    fn what_goes_on_into_the_next_page() {
        // The strict starts of a wait (0F 01 FA/FB) and of an rdpid (F3 [REX] 0F C7 /7).
        for tail in [
            &[0x0f][..],
            &[0x0f, 0x01],
            &[0xf3],
            &[0xf3, 0x0f],
            &[0xf3, 0x0f, 0xc7],
            &[0xf3, 0x41],
            &[0xf3, 0x41, 0x0f],
            &[0xf3, 0x41, 0x0f, 0xc7],
        ] {
            assert!(cut_short(tail), "{tail:02x?}");
        }
        // Nothing; whole instructions (ud2, pause, mwaitx, rdpid rax); other starts (66; F3 F3).
        for tail in [
            &[][..],
            &[0x0f, 0x0b],
            &[0xf3, 0x90],
            &[0x0f, 0x01, 0xfb],
            &[0xf3, 0x0f, 0xc7, 0xf8],
            &[0x66],
            &[0xf3, 0xf3],
        ] {
            assert!(!cut_short(tail), "{tail:02x?}");
        }
    }

    /// clzero (0F 01 FC); add rax, 0x40 (48 83 C0 40: REX.W 83 /0, ModRM 11 000 000); `cmp`;
    /// `jb` (72 rel8).
    fn loop_a(cmp: [u8; 3], jb: u8) -> Vec<u8> {
        let mut code = vec![0x0f, 0x01, 0xfc, 0x48, 0x83, 0xc0, 0x40];
        code.extend(cmp);
        code.extend([0x72, jb]);
        code
    }

    /// `mov` rax, a; `add` a, 0x40; clzero; `cmp` a, b; jb rel8 (7 bytes before the clzero).
    fn loop_b(mov: [u8; 3], add: [u8; 4], cmp: [u8; 3], jb: u8) -> Vec<u8> {
        let mut code = mov.to_vec();
        code.extend(add);
        code.extend([0x0f, 0x01, 0xfc]);
        code.extend(cmp);
        code.extend([0x72, jb]);
        code
    }

    /// Each loop vector through [`decode`] and through `crash::clzero` on the same bytes in a real
    /// page: this module recognises a loop exactly where `crash.rs` runs it whole (12 bytes on for
    /// loop A, 8 for loop B), so no thread is left inside bytes a patch overwrites.
    #[test]
    fn clzero_loops_are_decoded_as_crash_rs_runs_them() {
        #[repr(align(4096))]
        struct Page([u8; 0x1000]);
        #[repr(align(64))]
        struct Line([u8; 64]);
        let a = || Some(Insn::Clzero(vec![0x48, 0x83, 0xc0, 0x40]));
        let b = |cmp: [u8; 3]| Some(Insn::Clzero(cmp.to_vec()));
        // Loop B with a = rsi, b = rdi: mov rax, rsi (48 89, ModRM 11 110 000); add rsi, 0x40
        // (48 83, ModRM 11 000 110); cmp rsi, rdi (48 39, ModRM 11 111 110); jb -15 (F1).
        let (mov, add, cmp) = ([0x48, 0x89, 0xf0], [0x48, 0x83, 0xc6, 0x40], [0x48, 0x39, 0xfe]);
        let low = loop_b(mov, add, cmp, 0xf1);
        // (bytes, their offset in the page, the clzero's index in them, what decode finds)
        let vectors: Vec<(Vec<u8>, usize, usize, Option<Insn>)> = vec![
            // A: cmp rax, rbx (48 39, ModRM 11 011 000); jb -12 (F4) back to the clzero.
            (loop_a([0x48, 0x39, 0xd8], 0xf4), 0x800, 0, a()),
            // A: cmp rax, r15 (REX.WR 4C, ModRM 11 111 000).
            (loop_a([0x4c, 0x39, 0xf8], 0xf4), 0x800, 0, a()),
            // A: cmp r8, rdx (REX.WB 49, ModRM 11 010 000): not rax that steps.
            (loop_a([0x49, 0x39, 0xd0], 0xf4), 0x800, 0, None),
            // A: cmp rax, rax (ModRM 11 000 000): b is rax.
            (loop_a([0x48, 0x39, 0xc0], 0xf4), 0x800, 0, None),
            // A: jumps elsewhere, -13 and -11.
            (loop_a([0x48, 0x39, 0xd8], 0xf3), 0x800, 0, None),
            (loop_a([0x48, 0x39, 0xd8], 0xf5), 0x800, 0, None),
            // A: its 12 bytes end the page; with the last one cut off, it would leave the page.
            (loop_a([0x48, 0x39, 0xd8], 0xf4), 0x1000 - 12, 0, a()),
            (loop_a([0x48, 0x39, 0xd8], 0xf4)[..11].to_vec(), 0x1000 - 11, 0, None),
            // B: a = rsi, b = rdi.
            (low.clone(), 0x800, 7, b(cmp)),
            // B: a = r12, b = r13: mov rax, r12 (REX.WR 4C, ModRM 11 100 000); add r12, 0x40
            // (REX.WB 49, ModRM 11 000 100); cmp r12, r13 (REX.WRB 4D, ModRM 11 101 100).
            (loop_b([0x4c, 0x89, 0xe0], [0x49, 0x83, 0xc4, 0x40], [0x4d, 0x39, 0xec], 0xf1), 0x800, 7, b([0x4d, 0x39, 0xec])),
            // B: b = rax, cmp rsi, rax (ModRM 11 000 110).
            (loop_b(mov, add, [0x48, 0x39, 0xc6], 0xf1), 0x800, 7, None),
            // B: a = rax: mov rax, rax (ModRM 11 000 000); add rax, 0x40; cmp rax, rbx.
            (loop_b([0x48, 0x89, 0xc0], [0x48, 0x83, 0xc0, 0x40], [0x48, 0x39, 0xd8], 0xf1), 0x800, 7, None),
            // B: add rdi (ModRM 11 000 111), not the register moved and compared.
            (loop_b(mov, [0x48, 0x83, 0xc7, 0x40], cmp, 0xf1), 0x800, 7, None),
            // B: mov rax, rdi (ModRM 11 111 000), not the register added and compared (rsi;
            // cmp rsi, rbx: ModRM 11 011 110).
            (loop_b([0x48, 0x89, 0xf8], add, [0x48, 0x39, 0xde], 0xf1), 0x800, 7, None),
            // B: mov rcx, rsi (ModRM 11 110 001): into rcx, not rax.
            (loop_b([0x48, 0x89, 0xf1], add, cmp, 0xf1), 0x800, 7, None),
            // B: mov [rax], rsi (ModRM 00 110 000): a store, not a register move.
            (loop_b([0x48, 0x89, 0x30], add, cmp, 0xf1), 0x800, 7, None),
            // B: or rsi, 0x40 (48 83 /1, ModRM 11 001 110) in place of the add.
            (loop_b(mov, [0x48, 0x83, 0xce, 0x40], cmp, 0xf1), 0x800, 7, None),
            // B: jumps elsewhere, -14 and -12 (loop A's).
            (loop_b(mov, add, cmp, 0xf2), 0x800, 7, None),
            (loop_b(mov, add, cmp, 0xf4), 0x800, 7, None),
            // B: at the very start and the very end of the page; with a byte cut off before the
            // start or past the end, it would leave the page.
            (low.clone(), 0, 7, b(cmp)),
            (low.clone(), 0x1000 - 15, 7, b(cmp)),
            (low[1..].to_vec(), 0, 6, None),
            (low[..14].to_vec(), 0x1000 - 14, 7, None),
        ];
        for (code, offset, clzero, want) in vectors {
            let mut page = Box::new(Page([0xcc; 0x1000]));
            page.0[offset..offset + code.len()].copy_from_slice(&code);
            let at = offset + clzero;
            assert_eq!(decode(&page.0, at), want, "{code:02x?} at {offset:#x}");
            // crash.rs on the same bytes, with every register 0 but rax (a line of ours), so a
            // loop it runs ends after one pass.
            let mut line = Line([0xff; 64]);
            // SAFETY: a zeroed context is valid; `clzero` reads the page and zeroes `line`.
            let mut context: CONTEXT = unsafe { std::mem::zeroed() };
            let rip = page.0.as_ptr() as u64 + at as u64;
            context.Rip = rip;
            context.Rax = line.0.as_mut_ptr() as u64;
            // SAFETY: as above.
            assert!(unsafe { crate::crash::clzero(&mut context) });
            let whole = match &want {
                Some(Insn::Clzero(next)) if next.len() == 4 => 12,
                Some(_) => 8,
                None => 3,
            };
            assert_eq!(context.Rip - rip, whole, "{code:02x?} at {offset:#x}");
        }
    }

    /// Whether this CPU has CLZERO (CPUID 8000_0008h EBX bit 0).
    fn has_clzero() -> bool {
        __cpuid(0x8000_0000).eax >= 0x8000_0008 && __cpuid(0x8000_0008).ebx & 1 != 0
    }

    /// `code` (a function: rcx the start, rdx the end, r8 two words that get rcx and rdx after the
    /// loop) at a fresh place, faulting at `code[site]`: [`emulate`] patches it, and the function
    /// then zeroes lines 1..=3 of six from 5 bytes into line 1 (CLZERO takes `rax & !63`), keeps
    /// rcx and rdx, and returns `rax` as `rax_after` from the start says. Where the CPU has CLZERO,
    /// an unpatched copy does the same.
    fn patch_and_run(code: &[u8], site: usize, rax_after: u64) {
        type Loop = unsafe extern "system" fn(u64, u64, *mut [u64; 2]) -> u64;
        #[repr(align(64))]
        struct Lines([u8; 6 * 64]);
        let block = near(patch_and_run as *const () as usize).expect("a block");
        let (patched, plain) = (block, block + 0x100);
        // SAFETY: our block, which nothing runs yet; a zeroed context is valid, and its Rip is the
        // clzero of code that is ours.
        let now = unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), patched as *mut u8, code.len());
            std::ptr::copy_nonoverlapping(code.as_ptr(), plain as *mut u8, code.len());
            let mut context: CONTEXT = std::mem::zeroed();
            context.Rip = (patched + site) as u64;
            assert_eq!(emulate(&mut context), -1);
            assert_eq!(context.Rip, (patched + site) as u64);
            // Faulting there again (on the old bytes or the guard): resumed.
            assert_eq!(emulate(&mut context), -1);
            std::slice::from_raw_parts(patched as *const u8, code.len()).to_vec()
        };
        // A jump over the clzero and two bytes of the next instruction; the rest as it was.
        assert_eq!(now[site], 0xe9);
        assert_eq!((&now[..site], &now[site + 5..]), (&code[..site], &code[site + 5..]));
        let run = |f: usize| {
            let mut lines = Lines([0xff; 6 * 64]);
            let start = lines.0.as_mut_ptr() as u64 + 64 + 5;
            let end = start - 5 + 3 * 64;
            let mut regs = [0; 2];
            // SAFETY: the function zeroes lines 1..=3 of `lines` and writes `regs`.
            let rax = unsafe { std::mem::transmute::<usize, Loop>(f)(start, end, &mut regs) };
            (lines.0, rax.wrapping_sub(start), regs == [start, end])
        };
        let (lines, rax, kept) = run(patched);
        assert!(lines[..64].iter().all(|&b| b == 0xff), "line 0 untouched");
        assert!(lines[64..4 * 64].iter().all(|&b| b == 0), "lines 1..=3 zeroed");
        assert!(lines[4 * 64..].iter().all(|&b| b == 0xff), "lines 4 and 5 untouched");
        assert_eq!((rax, kept), (rax_after, true));
        if has_clzero() {
            assert_eq!(run(plain), (lines, rax, kept), "as the CPU does it");
        }
    }

    #[test]
    fn clzero_loop_a_is_patched_and_runs() {
        let code = [
            0x48, 0x89, 0xc8, // mov rax, rcx: REX.W 89 /r, ModRM 11 001 000
            0x49, 0x89, 0xd2, // mov r10, rdx: REX.WB, ModRM 11 010 010
            0x0f, 0x01, 0xfc, // clzero (offset 6)
            0x48, 0x83, 0xc0, 0x40, // add rax, 0x40
            0x4c, 0x39, 0xd0, // cmp rax, r10: REX.WR, ModRM 11 010 000
            0x72, 0xf4, // jb -12, to the clzero
            0x49, 0x89, 0x08, // mov [r8], rcx: REX.WB 89 /r, ModRM 00 001 000
            0x49, 0x89, 0x50, 0x08, // mov [r8+8], rdx: ModRM 01 010 000, disp8
            0xc3, // ret
        ];
        // rax ends at the first step at or past the end: 3 lines past the start.
        patch_and_run(&code, 6, 3 * 64);
    }

    #[test]
    fn clzero_loop_b_is_patched_and_runs() {
        let code = [
            0x49, 0x89, 0xc9, // mov r9, rcx: REX.WB 89 /r, ModRM 11 001 001
            0x4c, 0x89, 0xc8, // mov rax, r9: REX.WR, ModRM 11 001 000 (the loop's top, offset 3)
            0x49, 0x83, 0xc1, 0x40, // add r9, 0x40: REX.WB 83 /0, ModRM 11 000 001
            0x0f, 0x01, 0xfc, // clzero (offset 10)
            0x49, 0x39, 0xd1, // cmp r9, rdx: REX.WB 39 /r, ModRM 11 010 001
            0x72, 0xf1, // jb -15, to the mov
            0x49, 0x89, 0x08, // mov [r8], rcx
            0x49, 0x89, 0x50, 0x08, // mov [r8+8], rdx
            0xc3, // ret
        ];
        // rax ends at the last line's step: 2 lines past the start.
        patch_and_run(&code, 10, 2 * 64);
    }

    #[test]
    fn waits_are_patched_in_place_and_run() {
        let code = [
            0x0f, 0x01, 0xfa, // monitorx
            0x90, 0x90, 0x90, // nop
            0x0f, 0x01, 0xfb, // mwaitx, bytes 6..9: across an 8-byte boundary
            0xb8, 42, 0, 0, 0, // mov eax, 42 (B8+rd id)
            0xc3, // ret
        ];
        // mwaitx at the last two bytes of a page and the first of the next; mov eax, 42; ret.
        let across = [0x0f, 0x01, 0xfb, 0xb8, 42, 0, 0, 0, 0xc3];
        let f = near(waits_are_patched_in_place_and_run as *const () as usize).expect("a block");
        let g = f + 0x1000 - 2;
        // SAFETY: our block, which nothing runs yet; a zeroed context is valid, and its Rip is a
        // wait of code that is ours.
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), f as *mut u8, code.len());
            std::ptr::copy_nonoverlapping(across.as_ptr(), g as *mut u8, across.len());
            for site in [f, f + 6, g] {
                let mut context: CONTEXT = std::mem::zeroed();
                context.Rip = site as u64;
                assert_eq!(emulate(&mut context), -1);
                assert_eq!(emulate(&mut context), -1);
                assert_eq!(context.Rip, site as u64);
            }
            let now = std::slice::from_raw_parts(f as *const u8, code.len());
            let want = [0x0f, 0x1f, 0x00, 0x90, 0x90, 0x90, 0xf3, 0x90, 0x90, 0xb8, 42, 0, 0, 0, 0xc3];
            assert_eq!(now, want);
            let now = std::slice::from_raw_parts(g as *const u8, across.len());
            assert_eq!(now, [0xf3, 0x90, 0x90, 0xb8, 42, 0, 0, 0, 0xc3]);
            for f in [f, g] {
                assert_eq!(std::mem::transmute::<usize, extern "system" fn() -> u32>(f)(), 42);
            }
        }
    }

    #[test]
    fn rdpid_reads_the_processor_id() {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadAffinityMask};
        // SAFETY: pins this thread to processor 0 and puts its affinity back after.
        let was = unsafe { SetThreadAffinityMask(GetCurrentThread(), 1) };
        assert_ne!(was, 0);
        let mut aux = 0;
        // SAFETY: writes `aux` only.
        unsafe { __rdtscp(&mut aux) };
        for r in 0..16u8 {
            let modrm = 0xf8 | (r & 7);
            let code = if r < 8 { vec![0xf3, 0x0f, 0xc7, modrm] } else { vec![0xf3, 0x41, 0x0f, 0xc7, modrm] };
            // SAFETY: a zeroed context is valid; `emulate` reads `code` and writes the context.
            let mut context: CONTEXT = unsafe { std::mem::zeroed() };
            for n in 0..16 {
                *gpr(&mut context, n) = !0;
            }
            context.Rip = code.as_ptr() as u64;
            // SAFETY: as above.
            assert_eq!(unsafe { emulate(&mut context) }, -1);
            assert_eq!(context.Rip, code.as_ptr() as u64 + code.len() as u64);
            for n in 0..16 {
                let want = if n == r { u64::from(aux) } else { !0 };
                assert_eq!(*gpr(&mut context, n), want, "rdpid r{r}: r{n}");
            }
        }
        // rdpid rbx (F3 0F C7, ModRM 11 111 011) and rdpid r9 (F3 41 0F C7, ModRM 11 111 001),
        // with from one to all but one of their bytes at the end of a page, the rest in the next.
        // SAFETY: two fresh readable pages of ours; a zeroed context is valid.
        unsafe {
            let base = VirtualAlloc(std::ptr::null(), 0x2000, MEM_RESERVE | MEM_COMMIT, PAGE_EXECUTE_READWRITE);
            assert!(!base.is_null());
            for (code, r) in [(&[0xf3, 0x0f, 0xc7, 0xfb][..], 3), (&[0xf3, 0x41, 0x0f, 0xc7, 0xf9], 9)] {
                for in_page in 1..code.len() {
                    let at = base.cast::<u8>().add(0x1000 - in_page);
                    at.copy_from_nonoverlapping(code.as_ptr(), code.len());
                    let mut context: CONTEXT = std::mem::zeroed();
                    context.Rip = at as u64;
                    assert_eq!(emulate(&mut context), -1, "{code:02x?}, {in_page} in the page");
                    assert_eq!(context.Rip, at as u64 + code.len() as u64);
                    assert_eq!(*gpr(&mut context, r), u64::from(aux));
                }
            }
            VirtualFree(base, 0, MEM_RELEASE);
        }
        // Native RDPID (CPUID 7 ECX bit 22) reads the same.
        if __cpuid(0).eax >= 7 && __cpuid_count(7, 0).ecx & (1 << 22) != 0 {
            let native: u64;
            // SAFETY: rdpid rax writes rax only.
            unsafe { std::arch::asm!(".byte 0xf3, 0x0f, 0xc7, 0xf8", out("rax") native) };
            assert_eq!(native, u64::from(aux));
        }
        // SAFETY: as above.
        unsafe { SetThreadAffinityMask(GetCurrentThread(), was) };
    }

    #[test]
    fn other_faults_are_left_to_crash_rs() {
        // ud2 (0F 0B); clwb [rax] (66 0F AE /6, ModRM 00 110 000); a clzero outside a loop.
        for code in [&[0x0f, 0x0b][..], &[0x66, 0x0f, 0xae, 0x30], &[0x0f, 0x01, 0xfc]] {
            let mut bytes = [0xcc; 16];
            bytes[..code.len()].copy_from_slice(code);
            // SAFETY: a zeroed context is valid; `emulate` reads `bytes` and writes nothing.
            let mut context: CONTEXT = unsafe { std::mem::zeroed() };
            context.Rip = bytes.as_ptr() as u64;
            // SAFETY: as above.
            assert_eq!(unsafe { emulate(&mut context) }, 0, "{code:02x?}");
            assert_eq!(context.Rip, bytes.as_ptr() as u64);
            assert_eq!(&bytes[..code.len()], code);
        }
        // ud2 at the last two bytes of a page whose next page cannot be read: nothing past it is.
        use windows_sys::Win32::System::Memory::PAGE_NOACCESS;
        // SAFETY: two fresh pages of ours, the second made unreadable; a zeroed context is valid.
        unsafe {
            let page = VirtualAlloc(std::ptr::null(), 0x2000, MEM_RESERVE | MEM_COMMIT, PAGE_EXECUTE_READWRITE);
            assert!(!page.is_null());
            let mut old = 0;
            assert_ne!(VirtualProtect(page.cast::<u8>().add(0x1000).cast(), 0x1000, PAGE_NOACCESS, &mut old), 0);
            let ud2 = page.cast::<u8>().add(0x1000 - 2);
            ud2.copy_from_nonoverlapping([0x0f, 0x0b].as_ptr(), 2);
            let mut context: CONTEXT = std::mem::zeroed();
            context.Rip = ud2 as u64;
            assert_eq!(emulate(&mut context), 0);
            VirtualFree(page, 0, MEM_RELEASE);
        }
    }

    #[test]
    fn a_wait_across_pages_of_two_protections_is_not_patched() {
        use windows_sys::Win32::System::Memory::PAGE_EXECUTE_READ;
        // mwaitx at the last two bytes of a page and the first of the next, which is made
        // read-execute: one protection could not be put back over both.
        // SAFETY: two fresh pages of ours, kept (a site is remembered for good); a zeroed context
        // is valid.
        unsafe {
            let base = VirtualAlloc(std::ptr::null(), 0x2000, MEM_RESERVE | MEM_COMMIT, PAGE_EXECUTE_READWRITE);
            assert!(!base.is_null());
            let site = base.cast::<u8>().add(0x1000 - 2);
            site.copy_from_nonoverlapping([0x0f, 0x01, 0xfb].as_ptr(), 3);
            let mut old = 0;
            assert_ne!(VirtualProtect(base.cast::<u8>().add(0x1000).cast(), 0x1000, PAGE_EXECUTE_READ, &mut old), 0);
            let mut context: CONTEXT = std::mem::zeroed();
            context.Rip = site as u64;
            assert_eq!(emulate(&mut context), 0);
            assert_eq!(emulate(&mut context), 0);
            assert_eq!(context.Rip, site as u64);
            assert_eq!(std::slice::from_raw_parts(site, 3), [0x0f, 0x01, 0xfb]);
        }
    }
}
