//! `VICTORY_LOD_SCALE=<factor>`, `VICTORY_FAR_SCALE=<factor>`, `VICTORY_SHADOW_SCALE=<factor>` and
//! `VICTORY_SHADOW_CASCADES=<at most>`: the title's LOD distances, its camera's far plane, its
//! directional shadow's distance and cascade count, changed at the one place each is read
//! (game_scarlett_master.exe 1.0.2.1, image offsets).
//!
//! The title's timecycle keyframe is a flat f32 array rebuilt every update step (a store into it
//! would be lost or seen half the time); `lod_mult` (variable 0x533) is read once a frame by the
//! LOD-scale update, whose product scales every LOD distance and tier; `far_clip` (0x531) by the
//! leaf that sets the camera's far plane; the shadow's count (0xb0) and distance multiplier (0xb1)
//! by the shadow setup. Each read, an 8-byte `vmovss xmm, [rip+disp32]`, becomes a jump to a stub
//! of ours that makes the same load and multiplies it by a factor we keep beside the stub (or, for
//! the count, takes the smaller of it and ours), then jumps back. The title's value (weather, time of day, its own modifiers) stays;
//! the factor can change at any time (an aligned 32-bit store), so `VICTORY_AB` phases work.
//!
//! The bytes there are checked first by length and BLAKE3 (no bytes of the title are kept here);
//! another build is said and left alone. The stub's load is the title's own instruction, copied
//! from the mapped image when the stub is made, its displacement made relative to the stub.

use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// A read to change: its offset, the window hashed from it, the operation that follows the load
/// in the stub (`vmulss` or `vminss` of the load's register by a `[rip+disp32]` operand, our own
/// encoding), the switch, what it does, and the value that changes nothing.
pub struct Read {
    pub at: usize,
    pub len: usize,
    pub hash: &'static str,
    mul: [u8; 4],
    pub switch: &'static str,
    what: &'static str,
    neutral: f32,
    /// For the LOD read: `vcomiss` and `vmaxss` of the load's register with a `[rip+disp32]`
    /// operand, our own encodings. The title takes another path below 0.2 (+0x3e57934): a value
    /// of its own below that is left alone, ours is held at 0.2 or more.
    floor: Option<([u8; 4], [u8; 4])>,
}

/// `vmovss xmm11, [lod_mult]` in the LOD-scale update (+0x3e571f0); 25 bytes to an instruction
/// boundary, unique in the file.
pub const LOD: Read = Read {
    at: 0x3e57472,
    len: 25,
    hash: "2f9ef8dc947888283c8c676ec8c9ddd6f9a9b8e1d96c7d7ab1fc5337f9babb4d",
    mul: [0xc5, 0x22, 0x59, 0x1d], // vmulss xmm11, xmm11, [rip+disp32]
    switch: "VICTORY_LOD_SCALE",
    what: "LOD distances",
    neutral: 1.0,
    floor: Some((
        [0xc5, 0x78, 0x2f, 0x1d], // vcomiss xmm11, [rip+disp32]
        [0xc5, 0x22, 0x5f, 0x1d], // vmaxss xmm11, xmm11, [rip+disp32]
    )),
};

/// `vmovss xmm0, [far_clip]` at the entry of the leaf that sets the camera's far plane
/// (+0x1bcd9b0); 25 bytes to an instruction boundary, unique in the file.
pub const FAR: Read = Read {
    at: 0x1bcd9b0,
    len: 25,
    hash: "1333384dd3b7d1b08a6c5f5fa379f3797ba1926c2498084bca9a7ada2e1712bc",
    mul: [0xc5, 0xfa, 0x59, 0x05], // vmulss xmm0, xmm0, [rip+disp32]
    switch: "VICTORY_FAR_SCALE",
    what: "the camera's far plane",
    neutral: 1.0,
    floor: None,
};

/// `vmovss xmm6, [dir_shadow_num_cascades]` in the shadow setup (+0x980640); 25 bytes to an
/// instruction boundary, unique in the file. The title keeps at least 2 and may force 4 in some
/// modes (+0x9807bb), which this read does not see.
pub const CASCADES: Read = Read {
    at: 0x980657,
    len: 25,
    hash: "65da1c166b2267804c2a484c98224b54530db3e319afc87273395fe11ea9f9f6",
    mul: [0xc5, 0xca, 0x5d, 0x35], // vminss xmm6, xmm6, [rip+disp32]
    switch: "VICTORY_SHADOW_CASCADES",
    what: "the directional shadow's cascades",
    neutral: 16.0,
    floor: None,
};

/// `vmovss xmm6, [dir_shadow_distance_multiplier]` in the same setup; 29 bytes to an instruction
/// boundary, unique in the file. The title may hold it at its setting's value when that is above
/// 1 (+0x980786).
pub const SHADOW: Read = Read {
    at: 0x98072c,
    len: 29,
    hash: "eef96ad3cef672543b6acd103abec81436ecc4a0cad2192dc315bcdfc01bc5e4",
    mul: [0xc5, 0xca, 0x59, 0x35], // vmulss xmm6, xmm6, [rip+disp32]
    switch: "VICTORY_SHADOW_SCALE",
    what: "the directional shadow's distance",
    neutral: 1.0,
    floor: None,
};

/// Every read this module changes.
pub const READS: [&Read; 4] = [&LOD, &FAR, &CASCADES, &SHADOW];

/// The length of the title's load at each read.
const LOAD: usize = 8;
/// Where the factor is kept in a stub's memory, and the LOD read's floor after it.
const FACTOR_AT: usize = 64;
const FLOOR_AT: usize = 68;
/// The LOD read's floor: the title's other path is below it.
const FLOOR: f32 = 0.2;

/// The factor's address for each of [`READS`] once patched (0: not).
static FACTORS: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];

fn slot(read: &Read) -> usize {
    READS.iter().position(|r| r.at == read.at).unwrap_or(0)
}

/// A factor as asked: 0.3 ..= 2 (below 0.2 the title's LOD code takes another path); a cascade
/// count 1 ..= 4, whole.
pub fn parse(read: &Read, value: &str) -> Option<f32> {
    let f = value.trim().parse::<f32>().ok().filter(|f| f.is_finite())?;
    Some(if read.at == CASCADES.at { f.round().clamp(1.0, 4.0) } else { f.clamp(0.3, 2.0) })
}

/// The factor `read` is asked for, if any.
pub fn asked(read: &Read) -> Option<f32> {
    parse(read, &std::env::var(read.switch).ok()?)
}

/// Whether `VICTORY_AB` names the switch (then it starts at 1 and its phases set it).
/// (Only in diagnostics builds, which have the phases, and only for a `VICTORY_AB` they take:
/// more than a second, at most 8 switches; otherwise the asked factor holds from the start.)
fn in_ab(read: &Read) -> bool {
    cfg!(feature = "diagnostics")
        && std::env::var("VICTORY_AB").is_ok_and(|ab| {
            let mut parts = ab.split(',').map(str::trim);
            let seconds = parts.next().and_then(|s| s.parse::<f64>().ok()).is_some_and(|s| s > 1.0);
            let switches: Vec<&str> = parts.filter(|s| !s.is_empty()).collect();
            seconds && switches.len() <= 8 && switches.contains(&read.switch)
        })
}

/// Sets the factor of a patched read (its neutral value: as the title has it).
/// Returns the factor now in the stub's memory (read back), or `None` when the read is not patched.
pub fn set(read: &Read, factor: f32) -> Option<f32> {
    let at = FACTORS[slot(read)].load(Relaxed);
    (at != 0).then(|| {
        // SAFETY: our stub's memory, which stays; aligned 32-bit stores and loads the title's
        // thread reads whole.
        unsafe {
            std::ptr::write_volatile(at as *mut u32, factor.to_bits());
            f32::from_bits(std::ptr::read_volatile(at as *const u32))
        }
    })
}

/// A `VICTORY_AB` phase turned `switch` on or off: its asked factor, or its neutral value.
pub fn ab_changed(switch: &str, on: bool) {
    for read in READS {
        if read.switch == switch
            && let Some(factor) = asked(read)
        {
            let now = set(read, if on { factor } else { read.neutral });
            tracing::info!(on, now = ?now, "{}: the title's read now gets this factor", read.switch);
        }
    }
}

/// The stub for `read` at `stub`: the title's load (`load`, its 8 bytes as found at `at`)
/// re-aimed from `stub`, the operation with the factor at `stub + FACTOR_AT`, the jump back. With
/// a floor: the title's value below [`FLOOR`] (or not a number) skips the operation, and the
/// result is held at [`FLOOR`] or more (the flags are written again by the title's next
/// instruction there).
fn stub_code(read: &Read, at: usize, stub: usize, load: [u8; LOAD]) -> Option<Vec<u8>> {
    let disp = i32::from_le_bytes([load[4], load[5], load[6], load[7]]);
    let target = (at as i64 + LOAD as i64 + i64::from(disp)) as usize;
    let rel = |from_end: usize, to: usize| i32::try_from(to as i64 - from_end as i64).ok().map(i32::to_le_bytes);
    let mut code = load[..4].to_vec();
    code.extend(rel(stub + LOAD, target)?);
    match read.floor {
        None => {
            code.extend(read.mul);
            code.extend(rel(stub + 2 * LOAD, stub + FACTOR_AT)?);
        }
        Some((compare, max)) => {
            code.extend(compare);
            code.extend(rel(stub + 2 * LOAD, stub + FLOOR_AT)?);
            code.extend([0x72, 2 * LOAD as u8]); // jb over the two that follow
            code.extend(read.mul);
            code.extend(rel(stub + 3 * LOAD + 2, stub + FACTOR_AT)?);
            code.extend(max);
            code.extend(rel(stub + 4 * LOAD + 2, stub + FLOOR_AT)?);
        }
    }
    code.extend(crate::console_insn::jump(stub + code.len(), at + LOAD)?);
    Some(code)
}

/// Patches `read` in the image of `size` bytes at `base` with the factor `factor`: whether it did.
///
/// # Safety
/// The image stays mapped and no thread runs its code yet.
#[cfg(windows)]
pub unsafe fn apply(base: usize, size: usize, read: &Read, factor: f32) -> bool {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let site = format_args!("{:#x}", read.at);
    if read.at.checked_add(read.len).is_none_or(|end| end > size) {
        tracing::warn!(site = %site, "{}: not patched, outside the image", read.switch);
        return false;
    }
    let at = base + read.at;
    // SAFETY: inside the mapped image (checked above).
    let there = unsafe { std::slice::from_raw_parts(at as *const u8, read.len) };
    if blake3::hash(there).to_hex().as_str() != read.hash {
        tracing::warn!(site = %site, "{}: not patched, the title's bytes there are not the ones expected (another build?)", read.switch);
        return false;
    }
    let mut load = [0u8; LOAD];
    load.copy_from_slice(&there[..LOAD]);
    let Some(stub) = crate::console_insn::near(at) else {
        tracing::warn!(site = %site, "{}: not patched, no memory for a stub near it", read.switch);
        return false;
    };
    let (Some(code), Some(jump)) = (stub_code(read, at, stub, load), crate::console_insn::jump(at, stub)) else {
        tracing::warn!(site = %site, "{}: not patched, a displacement does not reach", read.switch);
        return false;
    };
    // SAFETY: our stub's memory (64 KiB, executable and writable), and the title's 8 bytes there
    // made writable for this and put back; nothing runs them yet.
    unsafe {
        std::ptr::copy_nonoverlapping(code.as_ptr(), stub as *mut u8, code.len());
        std::ptr::write_volatile((stub + FACTOR_AT) as *mut u32, factor.to_bits());
        std::ptr::write_volatile((stub + FLOOR_AT) as *mut u32, FLOOR.to_bits());
        FlushInstructionCache(GetCurrentProcess(), stub as *const _, FLOOR_AT + 4);
        let mut old = 0;
        if VirtualProtect(at as *const _, LOAD, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            tracing::warn!(site = %site, "{}: not patched, Windows would not make it writable", read.switch);
            return false;
        }
        std::ptr::copy_nonoverlapping(jump.as_ptr(), at as *mut u8, jump.len());
        std::ptr::copy_nonoverlapping([0x0f, 0x1f, 0x00].as_ptr(), (at + jump.len()) as *mut u8, 3);
        VirtualProtect(at as *const _, LOAD, old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), at as *const _, LOAD);
    }
    FACTORS[slot(read)].store(stub + FACTOR_AT, Relaxed);
    tracing::info!(site = %site, factor, "{}: {} scaled at the title's one read", read.switch, read.what);
    true
}

/// Patches every read whose switch is set: its factor, or its neutral value while `VICTORY_AB`
/// phases set it.
///
/// # Safety
/// As [`apply`].
#[cfg(windows)]
pub unsafe fn apply_asked(base: usize, size: usize) {
    for read in READS {
        if let Some(factor) = asked(read) {
            let start = if in_ab(read) { read.neutral } else { factor };
            // SAFETY: as this function's.
            unsafe { apply(base, size, read, start) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factors_and_stubs() {
        assert_eq!(parse(&LOD, "0.75"), Some(0.75));
        assert_eq!(parse(&LOD, "0.1"), Some(0.3));
        assert_eq!(parse(&SHADOW, "9"), Some(2.0));
        assert_eq!(parse(&LOD, "x"), None);
        assert_eq!(parse(&CASCADES, "3"), Some(3.0));
        assert_eq!(parse(&CASCADES, "0"), Some(1.0));
        assert_eq!(parse(&CASCADES, "2.6"), Some(3.0));
        assert_eq!(READS.iter().map(|r| slot(r)).collect::<Vec<_>>(), [0, 1, 2, 3]);
        // A load of [rip+0x100] at 0x1000, its stub at 0x5000.
        let load = [0xc5, 0x7a, 0x10, 0x1d, 0x00, 0x01, 0x00, 0x00];
        let code = stub_code(&SHADOW, 0x1000, 0x5000, load).unwrap();
        assert_eq!(code.len(), 21);
        // The load still reaches 0x1108: from the stub's 0x5008, -0x3f00.
        assert_eq!(&code[..4], &load[..4]);
        assert_eq!(i32::from_le_bytes(code[4..8].try_into().unwrap()), 0x1108 - 0x5008);
        assert_eq!(&code[8..12], &SHADOW.mul);
        // The factor at 0x5040, from the multiply's end 0x5010.
        assert_eq!(i32::from_le_bytes(code[12..16].try_into().unwrap()), 0x30);
        // Back to 0x1008, from the jump's end 0x5015.
        assert_eq!(code[16], 0xe9);
        assert_eq!(i32::from_le_bytes(code[17..21].try_into().unwrap()), 0x1008 - 0x5015);
        // The LOD read: load, compare with the floor, jb over multiply and max, jump back.
        let lod = stub_code(&LOD, 0x1000, 0x5000, load).unwrap();
        assert_eq!(lod.len(), 39);
        assert_eq!(&lod[8..12], &LOD.floor.unwrap().0);
        assert_eq!(i32::from_le_bytes(lod[12..16].try_into().unwrap()), 0x5044 - 0x5010);
        assert_eq!(&lod[16..18], &[0x72, 16]);
        assert_eq!(&lod[18..22], &LOD.mul);
        assert_eq!(i32::from_le_bytes(lod[22..26].try_into().unwrap()), 0x5040 - 0x501a);
        assert_eq!(&lod[26..30], &LOD.floor.unwrap().1);
        assert_eq!(i32::from_le_bytes(lod[30..34].try_into().unwrap()), 0x5044 - 0x5022);
        assert_eq!(lod[34], 0xe9);
        assert_eq!(i32::from_le_bytes(lod[35..39].try_into().unwrap()), 0x1008 - 0x5027);
        assert!(lod.len() <= FACTOR_AT);
    }
}
