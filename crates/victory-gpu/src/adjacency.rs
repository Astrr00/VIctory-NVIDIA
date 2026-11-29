//! Whether textures the pool places at 4 KiB multiples (`VICTORY_POOL_SMALL`)
//! keep to the bytes the host says they take: two of the title's small shapes
//! side by side in one block as `pool::texture` places them, each filled by
//! copies with a byte of its own, in both orders, and read back.
//!
//! `cargo test -p victory-gpu --locked neighbours_keep_to_their_bytes -- --ignored --nocapture`

use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter1, IDXGIFactory4};
use windows::core::Interface;

const SMALL: u64 = D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT as u64;
const FIRST: u64 = 0x6000;
const OF_A: u8 = 0xAA;
const OF_B: u8 = 0x55;

struct Gpu {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    value: u64,
}

impl Gpu {
    unsafe fn new(device: &ID3D12Device) -> Gpu {
        unsafe {
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                .unwrap();
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
            list.Close().unwrap();
            let fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            Gpu { device: device.clone(), queue, allocator, list, fence, value: 0 }
        }
    }

    /// Runs what `record` records, alone on the queue, and waits for it.
    unsafe fn run(&mut self, record: impl FnOnce(&ID3D12GraphicsCommandList)) {
        unsafe {
            self.allocator.Reset().unwrap();
            self.list.Reset(&self.allocator, None).unwrap();
            record(&self.list);
            self.list.Close().unwrap();
            self.queue.ExecuteCommandLists(&[Some(self.list.cast().unwrap())]);
            self.value += 1;
            self.queue.Signal(&self.fence, self.value).unwrap();
            while self.fence.GetCompletedValue() < self.value {
                std::thread::yield_now();
            }
            if let Err(e) = self.device.GetDeviceRemovedReason() {
                panic!("device removed: {e}");
            }
        }
    }

    unsafe fn buffer(&self, kind: D3D12_HEAP_TYPE, bytes: u64, state: D3D12_RESOURCE_STATES) -> ID3D12Resource {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut made: Option<ID3D12Resource> = None;
        let heap = D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() };
        unsafe { self.device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut made) }.unwrap();
        made.unwrap()
    }

    /// Every subresource of `texture` made of `byte`, by copies from an upload
    /// buffer laid out by its own footprints.
    unsafe fn fill(&mut self, texture: &ID3D12Resource, desc: &D3D12_RESOURCE_DESC, byte: u8) {
        let layout = unsafe { Layout::of(&self.device, desc) };
        unsafe {
            let upload = self.buffer(D3D12_HEAP_TYPE_UPLOAD, layout.total, D3D12_RESOURCE_STATE_GENERIC_READ);
            let mut data = std::ptr::null_mut();
            upload.Map(0, None, Some(&mut data)).unwrap();
            std::ptr::write_bytes(data.cast::<u8>(), byte, layout.total as usize);
            upload.Unmap(0, None);
            self.run(|list| {
                for (i, s) in layout.subs.iter().enumerate() {
                    list.CopyTextureRegion(&at_sub(texture, i as u32), 0, 0, 0, &at_footprint(&upload, s.0), None);
                }
            });
        }
    }

    /// The first byte of `texture` that is not `byte`, as a sentence, and how
    /// many are not.
    unsafe fn check(&mut self, texture: &ID3D12Resource, desc: &D3D12_RESOURCE_DESC, byte: u8) -> Result<(), String> {
        let layout = unsafe { Layout::of(&self.device, desc) };
        unsafe {
            let back = self.buffer(D3D12_HEAP_TYPE_READBACK, layout.total, D3D12_RESOURCE_STATE_COPY_DEST);
            self.run(|list| {
                list.ResourceBarrier(&[crate::host::transition(
                    texture,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                for (i, s) in layout.subs.iter().enumerate() {
                    list.CopyTextureRegion(&at_footprint(&back, s.0), 0, 0, 0, &at_sub(texture, i as u32), None);
                }
            });
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data)).unwrap();
            let bytes = std::slice::from_raw_parts(data.cast::<u8>(), layout.total as usize);
            let (mut first, mut bad, mut theirs) = (None, 0u64, 0u64);
            for (i, (f, rows, row)) in layout.subs.iter().enumerate() {
                for r in 0..*rows as u64 {
                    let start = (f.Offset + r * u64::from(f.Footprint.RowPitch)) as usize;
                    for (k, &v) in bytes[start..start + *row as usize].iter().enumerate() {
                        if v != byte {
                            bad += 1;
                            theirs += u64::from(v == (OF_A ^ OF_B ^ byte));
                            first.get_or_insert_with(|| {
                                let levels = u32::from(desc.MipLevels);
                                format!(
                                    "subresource {i} (mip {}, slice {}) block row {r} byte {k} (readback offset {:#x}): {v:#04x}",
                                    i as u32 % levels,
                                    i as u32 / levels,
                                    start + k
                                )
                            });
                        }
                    }
                }
            }
            back.Unmap(0, None);
            match first {
                None => Ok(()),
                Some(first) => Err(format!("{first}; {bad} bad bytes, {theirs} of them the neighbour's")),
            }
        }
    }
}

/// A texture's copyable footprints: per subresource the footprint, its rows
/// (of blocks) and the bytes of a row; the bytes of all.
struct Layout {
    subs: Vec<(D3D12_PLACED_SUBRESOURCE_FOOTPRINT, u32, u64)>,
    total: u64,
}

impl Layout {
    unsafe fn of(device: &ID3D12Device, desc: &D3D12_RESOURCE_DESC) -> Layout {
        let n = u32::from(desc.MipLevels) * u32::from(desc.DepthOrArraySize);
        let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); n as usize];
        let mut rows = vec![0u32; n as usize];
        let mut row = vec![0u64; n as usize];
        let mut total = 0;
        unsafe {
            device.GetCopyableFootprints(
                desc,
                0,
                n,
                0,
                Some(footprints.as_mut_ptr()),
                Some(rows.as_mut_ptr()),
                Some(row.as_mut_ptr()),
                Some(&mut total),
            );
        }
        Layout { subs: footprints.into_iter().zip(rows).zip(row).map(|((f, n), r)| (f, n, r)).collect(), total }
    }
}

fn at_sub(texture: &ID3D12Resource, sub: u32) -> D3D12_TEXTURE_COPY_LOCATION {
    D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer; the location never releases it.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: sub },
    }
}

fn at_footprint(buffer: &ID3D12Resource, footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT) -> D3D12_TEXTURE_COPY_LOCATION {
    D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as in `at_sub`.
        pResource: unsafe { std::mem::transmute_copy(buffer) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
    }
}

fn texture(width: u64, height: u32, slices: u16, levels: u16, format: DXGI_FORMAT) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: width,
        Height: height,
        DepthOrArraySize: slices,
        MipLevels: levels,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    }
}

fn name(d: &D3D12_RESOURCE_DESC) -> String {
    let format = match d.Format {
        DXGI_FORMAT_BC1_UNORM => "BC1",
        DXGI_FORMAT_BC3_UNORM => "BC3",
        DXGI_FORMAT_BC4_UNORM => "BC4",
        DXGI_FORMAT_BC5_UNORM => "BC5",
        DXGI_FORMAT_BC7_UNORM => "BC7",
        DXGI_FORMAT_R8G8B8A8_UNORM => "RGBA8",
        _ => "?",
    };
    format!("{}x{}x{} {format} {} levels", d.Width, d.Height, d.DepthOrArraySize, d.MipLevels)
}

/// A of `a` at `at_a`, B of `b` at `at_b`, filled in that order (or B
/// first), both read back.
unsafe fn case(
    gpu: &mut Gpu,
    heap: &ID3D12Heap,
    (a, at_a): (&D3D12_RESOURCE_DESC, u64),
    (b, at_b): (&D3D12_RESOURCE_DESC, u64),
    b_first: bool,
) -> Result<(), String> {
    let placed = |d: &D3D12_RESOURCE_DESC, at| {
        let mut made: Option<ID3D12Resource> = None;
        unsafe { gpu.device.CreatePlacedResource(heap, at, d, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut made) }
            .map_err(|e| format!("CreatePlacedResource at {at:#x}: {e}"))
            .map(|()| made.unwrap())
    };
    let (ta, tb) = (placed(a, at_a)?, placed(b, at_b)?);
    unsafe {
        if b_first {
            gpu.fill(&tb, b, OF_B);
            gpu.fill(&ta, a, OF_A);
        } else {
            gpu.fill(&ta, a, OF_A);
            gpu.fill(&tb, b, OF_B);
        }
        let (in_a, in_b) = (gpu.check(&ta, a, OF_A), gpu.check(&tb, b, OF_B));
        match (in_a, in_b) {
            (Ok(()), Ok(())) => Ok(()),
            (a, b) => Err(format!("A: {} | B: {}", a.err().unwrap_or("ok".into()), b.err().unwrap_or("ok".into()))),
        }
    }
}

fn up(n: u64) -> u64 {
    n.next_multiple_of(SMALL)
}

/// Two of each small shape side by side in a block (B right after A, and B
/// right before A), then every pair of different shapes (B right after A),
/// each filled in both orders: neither may hold a byte of the other.
#[test]
#[ignore = "needs the host GPU; run with --ignored --nocapture"]
fn neighbours_keep_to_their_bytes() {
    let Some(host) = crate::host::host() else {
        let mut device: Option<ID3D12Device> = None;
        // SAFETY: plain creation.
        let made = unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device) };
        println!("no host device; D3D12CreateDevice(default adapter, 12_0) here: {made:?}");
        return;
    };
    // SAFETY: plain D3D12 calls on objects made here; every run is waited for
    // before what it names goes.
    unsafe {
        let device = &host.device;
        if let Ok(adapter) = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
            .and_then(|f| f.EnumAdapterByLuid::<IDXGIAdapter1>(device.GetAdapterLuid()))
            .and_then(|a| a.GetDesc1())
        {
            let name = String::from_utf16_lossy(&adapter.Description);
            println!("adapter: {} ({} MB own memory)", name.trim_end_matches('\0'), adapter.DedicatedVideoMemory >> 20);
        }
        let mut heap: Option<ID3D12Heap> = None;
        device
            .CreateHeap(
                &D3D12_HEAP_DESC {
                    SizeInBytes: 64 << 20,
                    Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                    Alignment: 0,
                    Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
                },
                &mut heap,
            )
            .unwrap();
        let heap = heap.unwrap();
        let mut gpu = Gpu::new(device);

        let mut shapes = Vec::new();
        for f in [DXGI_FORMAT_BC1_UNORM, DXGI_FORMAT_BC3_UNORM, DXGI_FORMAT_BC5_UNORM, DXGI_FORMAT_BC7_UNORM] {
            shapes.extend([texture(256, 256, 1, 9, f), texture(256, 256, 1, 7, f)]);
        }
        for f in [DXGI_FORMAT_BC1_UNORM, DXGI_FORMAT_BC3_UNORM, DXGI_FORMAT_BC7_UNORM] {
            shapes.push(texture(128, 128, 1, 8, f));
        }
        shapes.extend([
            texture(64, 64, 1, 7, DXGI_FORMAT_BC7_UNORM),
            texture(128, 128, 1, 8, DXGI_FORMAT_R8G8B8A8_UNORM),
            texture(64, 64, 1, 7, DXGI_FORMAT_R8G8B8A8_UNORM),
            texture(256, 64, 1, 9, DXGI_FORMAT_BC4_UNORM),
        ]);
        shapes.extend((2..=6).map(|n| texture(64, 64, n, 7, DXGI_FORMAT_BC7_UNORM)));

        let mut kept = Vec::new();
        let (mut failed, mut controls_seen) = (0, 0);
        for mut d in shapes {
            d.Alignment = 0;
            let big = device.GetResourceAllocationInfo(0, &[d]);
            d.Alignment = SMALL;
            let small = device.GetResourceAllocationInfo(0, &[d]);
            print!(
                "{:<26} at 4096: size {:#7x} align {:#7x} | at 0: size {:#7x} align {:#7x}",
                name(&d),
                small.SizeInBytes,
                small.Alignment,
                big.SizeInBytes,
                big.Alignment
            );
            if small.SizeInBytes == u64::MAX || small.Alignment != SMALL {
                println!(" | not at 4 KiB: skipped");
                continue;
            }
            println!();
            let next = FIRST + up(small.SizeInBytes);
            for (what, at_a, at_b) in [("B after A ", FIRST, next), ("B before A", next, FIRST)] {
                for b_first in [false, true] {
                    let result = case(&mut gpu, &heap, (&d, at_a), (&d, at_b), b_first);
                    let order = if b_first { "B then A" } else { "A then B" };
                    let said = result.as_ref().err().map_or("pass".into(), |e| format!("FAIL {e}"));
                    println!("    {what} (A {at_a:#x}, B {at_b:#x}), {order}: {said}");
                    failed += usize::from(result.is_err());
                }
            }
            // Control: B over A's last 4 KiB must be seen (both orders), or
            // that page holds none of A's texels.
            let over = (case(&mut gpu, &heap, (&d, FIRST), (&d, next - SMALL), false).is_err())
                & (case(&mut gpu, &heap, (&d, FIRST), (&d, next - SMALL), true).is_err());
            println!("    control: B over A's last 4 KiB (B {:#x}): {}", next - SMALL, if over { "seen" } else { "NOT seen" });
            controls_seen += usize::from(over);
            kept.push((d, small.SizeInBytes));
        }

        // Neighbours of another shape, as the pool has them.
        let (mut pairs, mut pairs_failed) = (0, 0);
        for (a, size) in &kept {
            for (b, _) in &kept {
                if std::ptr::eq(a, b) {
                    continue;
                }
                for b_first in [false, true] {
                    pairs += 1;
                    if let Err(e) = case(&mut gpu, &heap, (a, FIRST), (b, FIRST + up(*size)), b_first) {
                        pairs_failed += 1;
                        println!("FAIL A {} then B {} (B first: {b_first}): {e}", name(a), name(b));
                    }
                }
            }
        }
        println!("pairs of different shapes: {pairs} cases, {pairs_failed} failed");
        println!("device removed reason: {:?}", device.GetDeviceRemovedReason());
        assert!(controls_seen > 0, "the check sees no overlap at all");
        assert_eq!((failed, pairs_failed), (0, 0), "a texture held bytes of its neighbour or not its own");
    }
}
