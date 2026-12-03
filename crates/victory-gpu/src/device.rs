//! The device titles get from device creation, laid out as their inlined
//! code expects: the object header, then device fields. Its table starts
//! like the PC device interface (IUnknown, the object methods, then the
//! device methods in PC order); console additions follow. Methods we have
//! not written log their table offset and fail, so a run shows what to
//! write next.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;

use crate::object::{
    self, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, HRESULT, Iid, Object, S_FALSE, S_OK, Table, This,
    guid, guid_text,
};
use crate::{
    descriptor, dxgi, fence, frame, list, pipeline, query, queue, resource, root, signature,
};

/// What D3D returns when none of the requested feature levels is supported.
const UNSUPPORTED: HRESULT = 0x887A_0004_u32 as i32;

/// The device interface id (the same as on PC). Titles also import it as
/// data.
pub static IID: Iid = guid(
    0x189819f1,
    0x1db6,
    0x4b57,
    [0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85, 0xf7],
);

/// The levels the device answers to, as on PC: `ID3D12Device1` to
/// `ID3D12Device8`, and `ID3D12Device11`, which the title creates
/// its device as. Each level's table is the one before plus its methods.
const LEVEL_IIDS: [Iid; 9] = [
    guid(
        0x77acce80,
        0x638e,
        0x4e65,
        [0x88, 0x95, 0xc1, 0xf2, 0x33, 0x86, 0x86, 0x3e],
    ),
    guid(
        0x30baa41e,
        0xb15b,
        0x475c,
        [0xa0, 0xbb, 0x1a, 0xf5, 0xc5, 0xb6, 0x43, 0x28],
    ),
    guid(
        0x81dadc15,
        0x2bad,
        0x4392,
        [0x93, 0xc5, 0x10, 0x13, 0x45, 0xc4, 0xaa, 0x98],
    ),
    guid(
        0xe865df17,
        0xa9ee,
        0x46f9,
        [0xa4, 0x63, 0x30, 0x98, 0x31, 0x5a, 0xa2, 0xe5],
    ),
    guid(
        0x8b4f173b,
        0x2fea,
        0x4b80,
        [0x8f, 0x58, 0x43, 0x07, 0x19, 0x1a, 0xb9, 0x5d],
    ),
    guid(
        0xc70b221b,
        0x40e4,
        0x4a17,
        [0x89, 0xaf, 0x02, 0x5a, 0x07, 0x27, 0xa6, 0xdc],
    ),
    guid(
        0x5c014b53,
        0x68a1,
        0x4b9b,
        [0x8b, 0xd1, 0xdd, 0x60, 0x46, 0xb9, 0x35, 0x8b],
    ),
    guid(
        0x728f1fa2,
        0xea11,
        0x4a9f,
        [0x9b, 0x52, 0x9b, 0x42, 0xa4, 0x84, 0xd5, 0xc9],
    ),
    guid(
        0x5405c344,
        0xd457,
        0x444e,
        [0xb4, 0xdd, 0x23, 0x66, 0xe4, 0x5a, 0xee, 0x39],
    ),
];

/// Whether `iid` names the device: its first interface or a newer level.
pub(crate) fn is_device(iid: *const Iid) -> bool {
    object::is(iid, &[IID]) || object::is(iid, &LEVEL_IIDS)
}

/// The interface version these layouts were checked against (2.4). Both
/// Minecraft (March 2022) and the title (April 2026) pass it.
pub const CHECKED_VERSION: u32 = 0x0002_0004;

/// Feature level 12_2, what the console hardware supports.
const HIGHEST_FEATURE_LEVEL: u32 = 0xc200;

#[repr(C)]
pub struct Device {
    object: Object,
    /// GPU address of a null constant buffer; none yet.
    null_constant_buffer: u64,
    /// Byte 0 non-zero: calls the title would otherwise inline come to the
    /// table. The rest is reserved.
    out_of_line: [u32; 16],
}
const _: () = assert!(size_of::<Device>() == 0x58);

/// One device per process, as on the console.
pub(crate) static DEVICE: Device = Device {
    object: Object::new(&FUNCTIONS),
    null_constant_buffer: 0,
    out_of_line: [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
};

pub(crate) fn device() -> This {
    (&raw const DEVICE).cast()
}

/// Device creation: `(adapter, parameters, iid, out)`. The parameters start
/// with the interface version; the rest (ring and scratch sizes, features
/// to leave out) does not matter to us yet.
pub extern "system" fn create(
    _adapter: *const c_void,
    parameters: *const u32,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    if parameters.is_null() || iid.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes its parameters and an id.
    let (version, iid) = unsafe { (parameters.read(), &*iid) };
    tracing::info!(version = format_args!("{version:#x}"), "D3D12.X device");
    if version != CHECKED_VERSION {
        tracing::warn!(
            version = format_args!("{version:#x}"),
            "device layouts were checked against {CHECKED_VERSION:#x} only"
        );
    }
    if !is_device(iid) {
        tracing::warn!(iid = %guid_text(iid), "device created as an unknown interface");
        return E_NOINTERFACE;
    }
    if out.is_null() {
        return S_FALSE;
    }
    if *iid == LEVEL_IIDS[8] {
        NEWER.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    object::answer(object::DEVICE, iid, Some(device()), out)
}

/// Set when the title creates the device as `ID3D12Device11`. Its lists and
/// queues then have the newer layouts (two more methods each; see
/// `list` and `queue`), although the interface version stays 2.4.
/// shortcut: the creation interface is the only sign of the newer layouts
/// we have (the title, April 2026, versus Minecraft, March 2022);
/// look for a better one if a title breaks the rule.
static NEWER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn newer() -> bool {
    NEWER.load(std::sync::atomic::Ordering::Relaxed)
}

/// The device, or its DXGI side.
extern "system" fn query_interface(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = if is_device(iid) {
        Some(this)
    } else if object::is(iid, &dxgi::DEVICE_IIDS) {
        Some(dxgi::device())
    } else {
        None
    };
    object::answer(object::DEVICE, iid, found, out)
}

/// What `D3D12ConfigureVirtualMemoryX` takes and fills in.
#[repr(C)]
pub struct VirtualMemory {
    flags: u32,
    /// GPU page table size in 4 MiB pages.
    page_table_pages: u32,
    /// Memory kept across title processes for the frame buffer.
    preserved_bytes: u32,
    /// Out: the range graphics addresses fall in.
    lowest: u64,
    highest: u64,
}
const _: () = assert!(size_of::<VirtualMemory>() == 0x20);

/// `d3d12_xs!D3D12ConfigureVirtualMemoryX`, called before any graphics
/// allocation. The inputs size console structures we do not have; the
/// range out is all of user space, since GPU addresses are CPU addresses.
pub extern "system" fn configure_virtual_memory(config: *mut VirtualMemory) -> HRESULT {
    // SAFETY: the title passes its configuration (null is tolerated).
    let Some(config) = (unsafe { config.as_mut() }) else {
        return E_INVALIDARG;
    };
    tracing::info!(
        flags = config.flags,
        page_table_pages = config.page_table_pages,
        preserved_bytes = config.preserved_bytes,
        "graphics virtual memory"
    );
    (config.lowest, config.highest) = user_space();
    S_OK
}

fn user_space() -> (u64, u64) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};
        // SAFETY: plain data, filled in by the call.
        let mut info: SYSTEM_INFO = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer.
        unsafe { GetSystemInfo(&mut info) };
        (
            info.lpMinimumApplicationAddress as u64,
            info.lpMaximumApplicationAddress as u64,
        )
    }
    #[cfg(not(windows))]
    (0x1_0000, 0x7fff_fffe_ffff)
}

extern "system" fn node_count(_: This) -> u32 {
    1
}

/// Feature query 2: the highest of the requested feature levels we support.
#[repr(C)]
struct FeatureLevels {
    count: u32,
    requested: *const u32,
    highest: u32,
}

/// Feature query 0, what an RDNA 2 GPU reports. The console's layout has
/// one field more than PC's (index 11).
const OPTIONS: [u32; 16] = [
    1,  // double-precision shader operations
    1,  // output-merger logic operations
    2,  // minimum precision: 16-bit
    3,  // tiled resources tier
    3,  // resource binding tier
    1,  // stencil reference from pixel shaders
    1,  // typed UAV loads of more formats
    1,  // rasterizer-ordered views
    3,  // conservative rasterization tier
    40, // GPU address bits per resource
    0,  // 64 KiB standard swizzle
    0,  // console-only field
    0,  // cross-node sharing tier
    0,  // cross-adapter row-major textures
    1,  // viewport and render target index from any stage
    2,  // resource heap tier
];

extern "system" fn check_feature_support(
    _: This,
    feature: u32,
    data: *mut c_void,
    size: u32,
) -> HRESULT {
    const OPTIONS_QUERY: u32 = 0;
    const ARCHITECTURE: u32 = 1;
    const FEATURE_LEVELS: u32 = 2;
    const FORMAT_SUPPORT: u32 = 3;
    const MULTISAMPLE: u32 = 4;
    let expected = match feature {
        OPTIONS_QUERY => size_of_val(&OPTIONS),
        ARCHITECTURE => 16,
        FEATURE_LEVELS => size_of::<FeatureLevels>(),
        FORMAT_SUPPORT => 12,
        MULTISAMPLE => 16,
        _ => {
            tracing::warn!(feature, size, "device feature query not implemented");
            return E_NOTIMPL;
        }
    };
    if data.is_null() || size as usize != expected {
        return E_INVALIDARG;
    }
    match feature {
        OPTIONS_QUERY => {
            // SAFETY: checked size and non-null.
            unsafe { data.cast::<[u32; 16]>().write_unaligned(OPTIONS) };
            S_OK
        }
        ARCHITECTURE => {
            // SAFETY: checked size and non-null.
            let a = unsafe { &mut *data.cast::<[u32; 4]>() };
            if a[0] != 0 {
                return E_INVALIDARG; // one node only
            }
            // Not tile-based; unified, cache-coherent memory.
            a[1..].copy_from_slice(&[0, 1, 1]);
            S_OK
        }
        FORMAT_SUPPORT => {
            // SAFETY: checked size and non-null.
            let q = unsafe { &mut *data.cast::<[u32; 3]>() };
            // shortcut: every use of every format; answer from the host
            // device once there is one.
            q[1] = 0x7fff_ffff;
            q[2] = 0xffff;
            S_OK
        }
        MULTISAMPLE => {
            // SAFETY: checked size and non-null.
            let q = unsafe { &mut *data.cast::<[u32; 4]>() };
            // Format, sample count, flags in; one quality level out for the
            // counts the hardware has.
            q[3] = u32::from(matches!(q[1], 1 | 2 | 4 | 8));
            S_OK
        }
        _ => feature_levels(data),
    }
}

fn feature_levels(data: *mut c_void) -> HRESULT {
    // SAFETY: the caller checked size and non-null.
    let query = unsafe { &mut *data.cast::<FeatureLevels>() };
    if query.requested.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the title passes `count` levels.
    let requested = unsafe { std::slice::from_raw_parts(query.requested, query.count as usize) };
    match requested
        .iter()
        .copied()
        .filter(|&l| l <= HIGHEST_FEATURE_LEVEL)
        .max()
    {
        Some(level) => {
            query.highest = level;
            S_OK
        }
        None => UNSUPPORTED,
    }
}

/// Device methods 0x1c8 and 0x218 (`SLOT`). The title calls both
/// (title+0x2477578 and title+0x24800d5) as `(this, description, interface
/// id, out)`, asks for `ID3D12PipelineState`, and on success keeps the
/// object `out` names and draws with it; on failure it goes without that
/// pipeline, silently. What the descriptions hold is not known: the calls
/// fail as they always did, with `out` null, and the first ones log the
/// description's words and what its first word points at, so that the two
/// methods can be written.
/// shortcut: not implemented. Answering `S_OK` here without making the
/// pipeline would hand the title whatever its stack held as an object.
extern "system" fn unknown_pipeline<const SLOT: usize>(
    _: This,
    desc: *const u8,
    _iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    use std::sync::atomic::{AtomicU32, Ordering};
    static CALLS: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];
    let calls = CALLS[usize::from(SLOT == 0x218)].fetch_add(1, Ordering::Relaxed) + 1;
    if !out.is_null() {
        // SAFETY: the title's out pointer (a local of its own).
        unsafe { *out = std::ptr::null() };
    }
    // `VICTORY_PIPELINE_PIECES=1` (read once in `pipeline::pieces::asked`,
    // off by default; kem 807966e7 and after): make the pipeline from the
    // loose pieces the description names (`pipeline::pieces`): a compute
    // pipeline for 0x218, a graphics pipeline for 0x1c8. It is handed out as
    // any other pipeline, so the book, the library and `victory warm` take it.
    // A description not understood well enough to draw right is refused there
    // with its reason, logged once per reason and counted, and the call then
    // answers as with the switch unset. Unset, nothing here is different.
    #[cfg(windows)]
    if crate::pipeline::pieces::asked() {
        let made = match SLOT {
            0x218 => crate::pipeline::pieces::compute(desc, _iid, out),
            _ => crate::pipeline::pieces::graphics(desc, _iid, out),
        };
        let (answer, refusals) = pieces_counted(SLOT, made);
        if let Some(answer) = answer {
            return answer;
        }
        if calls <= 4 || calls.is_power_of_two() {
            tracing::info!(
                slot = format_args!("{:#x}", SLOT),
                calls,
                refused = refusals,
                "pipelines from pieces refused so far by this method"
            );
        }
    }
    if calls <= 4 || calls.is_power_of_two() {
        // Sixteen 64-bit words at `at`, read through the kernel: neither
        // pointer is known to be mapped.
        #[cfg(windows)]
        let words = |at: usize| -> Option<Vec<u64>> {
            let mut bytes = [0u8; 128];
            (at != 0 && crate::host::read_into(at as *const u8, &mut bytes)).then(|| {
                bytes
                    .as_chunks::<8>().0.iter()
                    .map(|c| c.iter().rev().fold(0u64, |v, &b| v << 8 | u64::from(b)))
                    .collect()
            })
        };
        #[cfg(not(windows))]
        let words = |_: usize| None::<Vec<u64>>;
        let description = words(desc as usize);
        #[cfg(windows)]
        if let Some(w) = &description {
            dump_parts(SLOT, calls, w);
            // The first word points at more (the 0x1c8 description's
            // shader list): its parts too, as word 100 on.
            if let Some(first) = words(w[0] as usize) {
                dump_parts(SLOT, calls + 100_000, &first);
            }
        }
        let first = description
            .as_ref()
            .and_then(|w| words(w[0] as usize));
        tracing::warn!(
            slot = format_args!("{:#x}", SLOT),
            calls,
            description = format_args!("{description:x?}"),
            first_points_at = format_args!("{first:x?}"),
            "a pipeline creation method that is not implemented: the title goes without this pipeline"
        );
    }
    E_NOTIMPL
}

/// Pipelines made from pieces and pieces refused, compute (0x218) then
/// graphics (0x1c8).
#[cfg(windows)]
static PIECES_MADE: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];
#[cfg(windows)]
static PIECES_REFUSED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Counts what `pipeline::pieces` made of a call of method `slot`: the
/// answer for the title when a pipeline was made (the first of each kind is
/// logged, later ones at powers of two), or none and how many this method
/// has refused (each distinct reason is logged once, with the count so far).
#[cfg(windows)]
fn pieces_counted(slot: usize, made: Result<HRESULT, &'static str>) -> (Option<HRESULT>, u64) {
    use std::sync::Mutex;
    use std::sync::atomic::Ordering::Relaxed;
    let (k, kind) = if slot == 0x218 { (0, "compute") } else { (1, "graphics") };
    match made {
        Ok(answer) => {
            let n = PIECES_MADE[k].fetch_add(1, Relaxed) + 1;
            if n.is_power_of_two() {
                tracing::info!(
                    slot = format_args!("{slot:#x}"),
                    kind,
                    made = n,
                    refused = PIECES_REFUSED[k].load(Relaxed),
                    answer = format_args!("{:#x}", answer as u32),
                    "a pipeline made from pieces (VICTORY_PIPELINE_PIECES; first of its kind, then at powers of two)"
                );
            }
            (Some(answer), PIECES_REFUSED[k].load(Relaxed))
        }
        Err(why) => {
            let n = PIECES_REFUSED[k].fetch_add(1, Relaxed) + 1;
            // (a handful of reasons at most: each is a string of the
            // parsers', so the list stays short)
            static REFUSED: Mutex<Vec<&str>> = Mutex::new(Vec::new());
            let mut refused = REFUSED.lock().unwrap_or_else(|e| e.into_inner());
            if !refused.contains(&why) {
                refused.push(why);
                tracing::warn!(
                    slot = format_args!("{slot:#x}"),
                    kind,
                    refused = n,
                    made = PIECES_MADE[k].load(Relaxed),
                    "a pipeline is not made from its pieces: {why} (logged once for this reason)"
                );
            }
            (None, n)
        }
    }
}

/// `len` bytes at `at`, read through the kernel (an address the title
/// passed, not known to be mapped); `None` if they cannot be read.
#[cfg(windows)]
fn title_bytes(at: u64, len: u64) -> Option<Vec<u8>> {
    let mut bytes = vec![0u8; usize::try_from(len).ok()?];
    (at != 0 && crate::host::read_into(at as *const u8, &mut bytes)).then_some(bytes)
}

/// `VICTORY_PIPELINE_PARTS=<folder>`: each part of the descriptions the
/// title passes to device methods 0x1c8 and 0x218 is written there once, as
/// `<slot>-<call>-<word>.bin` (game data: keep the folder outside the
/// repository), so that the formats can be read.
#[cfg(windows)]
fn dump_parts(slot: usize, call: u32, words: &[u64]) {
    if call > 16 {
        return;
    }
    dump_parts_always(slot, call, words);
}

/// [`dump_parts`] for any call number.
#[cfg(windows)]
fn dump_parts_always(slot: usize, call: u32, words: &[u64]) {
    static DIR: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    let Some(dir) = DIR.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_PARTS").map(Into::into)) else {
        return;
    };
    let _ = std::fs::create_dir_all(dir);
    let mut index = String::new();
    for (n, w) in words.iter().enumerate() {
        index.push_str(&format!("{n:2} {w:#x}
"));
    }
    let _ = std::fs::write(dir.join(format!("{slot:#x}-{call}-words.txt")), index);
    // Word 0: the root signature, ours: its serialized form.
    if let Some(blob) = words.first().and_then(|&w| crate::root::blob_of(w as This)) {
        let _ = std::fs::write(dir.join(format!("{slot:#x}-{call}-root.bin")), blob);
    }
    // A pointer followed by a plausible size: the part it names.
    for n in 1..words.len().saturating_sub(1) {
        let (at, len) = (words[n], words[n + 1]);
        if at > 0x10000 && (1..=0x10_0000).contains(&len)
            && let Some(bytes) = title_bytes(at, len)
        {
            let _ = std::fs::write(dir.join(format!("{slot:#x}-{call}-{n}.bin")), bytes);
        }
    }
}

/// With `VICTORY_PIPELINE_PARTS`: the first 32 0x218 calls whose package
/// does not translate, their parts (as [`dump_parts`] writes them, by
/// call number) and why, in `0x218-<call>-why.txt` (for working out the
/// root layout those packages leave out).
#[cfg(windows)]
fn dump_untranslated(call: u32, words: &[u64]) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static FOUND: AtomicU32 = AtomicU32::new(0);
    static DIR: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    let Some(dir) = DIR.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_PARTS").map(Into::into)) else {
        return;
    };
    if call <= 16 || FOUND.load(Ordering::Relaxed) >= 32 {
        return;
    }
    let Ok(package) = fspx_package(words) else {
        return;
    };
    let container = victory_shader::dxbc::build(&[(victory_shader::FourCC::ACCC, &package)]);
    if let Err(why) = crate::pipeline::translate_check(&container) {
        if FOUND.fetch_add(1, Ordering::Relaxed) >= 32 {
            return;
        }
        dump_parts_always(0x218, call, words);
        let _ = std::fs::write(dir.join(format!("0x218-{call}-why.txt")), why);
    }
}

/// Device method 0x218: a compute pipeline from the parts of a console
/// shader package, `(this, description, interface id, out)`. The
/// description (title+0x24800d5 makes them) is u64 words: the root
/// signature, then pointer and size of the pipeline registers (0x1c bytes:
/// thread-group size, wave32 flag, COMPUTE_PGM_RSRC1/2), of the pipeline
/// metadata (0x14, a hash), of the GFX10 code (GPU memory) and of the
/// program metadata (user data and resources); the same four parts an
/// `FSPX` package holds (`victory_shader::native::fspx_program`, the AMD
/// upscaler's form). They are put together as one and translated as a
/// container of it. A description that does not have that shape fails as
/// before, and says why once.
#[cfg(windows)]
extern "system" fn fspx_compute(this: This, desc: *const u8, iid: *const Iid, out: *mut This) -> HRESULT {
    use std::sync::atomic::{AtomicU32, Ordering};
    static CALLS: AtomicU32 = AtomicU32::new(0);
    let call = CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    if !out.is_null() {
        // SAFETY: the title's out pointer.
        unsafe { *out = std::ptr::null() };
    }
    let words: Option<Vec<u64>> = title_bytes(desc as u64, 16 * 8).map(|b| {
        b.as_chunks::<8>().0.iter().map(|c| u64::from_le_bytes(*c)).collect()
    });
    // Off unless `VICTORY_FSPX_COMPUTE=1`: with these pipelines made (those
    // whose shader translates) the title takes a compute path it did not
    // take without them, and the world drew flat grey but for the UI (RTX
    // 5070 Ti, 2026-11-28, two sessions; the session before, without this
    // method, drew it). Until that path draws right, none is made, as
    // before this method was.
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *OFF.get_or_init(|| std::env::var_os("VICTORY_FSPX_COMPUTE").is_none_or(|v| v != "1")) {
        if let Some(words) = &words {
            dump_untranslated(call, words);
        }
        return unknown_pipeline::<0x218>(this, desc, iid, out);
    }
    let Some(words) = words else {
        return unknown_pipeline::<0x218>(this, desc, iid, out);
    };
    dump_parts(0x218, call, &words);
    match fspx_package(&words) {
        Ok(package) => {
            let container = victory_shader::dxbc::build(&[(victory_shader::FourCC::ACCC, &package)]);
            let Some(hr) = crate::pipeline::create_compute_container(&container, iid, out) else {
                use std::sync::atomic::AtomicU64;
                static REFUSED: AtomicU64 = AtomicU64::new(0);
                let refused = REFUSED.fetch_add(1, Ordering::Relaxed) + 1;
                if refused <= 2 || refused.is_power_of_two() {
                    tracing::warn!(calls = call, refused, "device 0x218: its shader does not translate; the title goes without this pipeline");
                }
                return E_NOTIMPL;
            };
            if call <= 2 || call.is_power_of_two() {
                tracing::info!(calls = call, hr = format_args!("{hr:#x}"), code = words[6], "device 0x218: a compute pipeline from console shader parts");
            }
            hr
        }
        Err(why) => {
            if call <= 4 || call.is_power_of_two() {
                tracing::warn!(calls = call, why, words = format_args!("{words:x?}"), "device 0x218: not the shader parts expected; the title goes without this pipeline");
            }
            E_NOTIMPL
        }
    }
}

/// The FSPX package of a 0x218 description's parts (see [`fspx_compute`]),
/// checked by parsing it as the translator will.
#[cfg(windows)]
fn fspx_package(words: &[u64]) -> Result<Vec<u8>, &'static str> {
    fspx_package_from(words, |n| title_bytes(words[n], words[n + 1]))
}

/// [`fspx_package`] with the part named by words `n` and `n + 1` read by
/// `read(n)` (title memory, or a dump of it).
#[cfg(windows)]
fn fspx_package_from(words: &[u64], read: impl Fn(usize) -> Option<Vec<u8>>) -> Result<Vec<u8>, &'static str> {
    const PACKET: u64 = 0x1c;
    let part = |n: usize, most: u64| -> Result<Vec<u8>, &'static str> {
        let len = words[n + 1];
        if len == 0 || len > most {
            return Err("a part of an unexpected size");
        }
        read(n).filter(|b| b.len() as u64 == len).ok_or("a part that cannot be read")
    };
    if words.len() < 9 || words[2] != PACKET {
        return Err("no 0x1c-byte register packet second");
    }
    let parts = [
        (0u32, part(1, PACKET)?),
        (1, part(3, 0x1000)?),
        (6, part(5, 0x10_0000)?),
        (7, part(7, 0x1_0000)?),
    ];
    // "FSPX", version, entry count, size; 16-byte entries (kind, offset,
    // size, 0); the parts, each at a multiple of four.
    let header = 0x10 + 16 * parts.len();
    let mut data = Vec::new();
    let mut entries = Vec::new();
    for (kind, bytes) in &parts {
        let offset = header + data.len();
        entries.push((*kind, offset as u32, bytes.len() as u32));
        data.extend_from_slice(bytes);
        data.resize(data.len().next_multiple_of(4), 0);
    }
    let mut package = Vec::with_capacity(header + data.len());
    package.extend_from_slice(b"FSPX");
    for v in [1u32, parts.len() as u32, (header + data.len()) as u32] {
        package.extend_from_slice(&v.to_le_bytes());
    }
    for (kind, offset, len) in entries {
        for v in [kind, offset, len, 0] {
            package.extend_from_slice(&v.to_le_bytes());
        }
    }
    package.extend_from_slice(&data);
    victory_shader::native::fspx_program(&package).map_err(|e| match e {
        victory_shader::ShaderError::Malformed(why) => why,
        _ => "parts the translator does not take",
    })?;
    Ok(package)
}

/// The host device's state: the console's device is removed when the host's is
/// (VIctory 13185f5: the default answer, E_NOTIMPL, reads as a lost device).
extern "system" fn removed_reason(_: This) -> HRESULT {
    #[cfg(windows)]
    if let Some(host) = crate::host::host() {
        // SAFETY: a plain query.
        if let Err(e) = unsafe { host.device.GetDeviceRemovedReason() } {
            return e.code().0;
        }
    }
    S_OK
}

/// IUnknown 3, object methods 4, device methods 76 (0x18-0x290), then the
/// methods `ID3D12Device1` to `ID3D12Device8` add, in order: 3, 1, 3, 6, 9,
/// 1, 2, 9 (0x298-0x3a0, the console's own among them), then those of
/// `ID3D12Device9` to `ID3D12Device11`, whose console layout is unknown.
/// Every slot exists so that a call to one we have not written logs it.
static FUNCTIONS: Table<160> = {
    let mut f = object::d3d12_object(object::missing_table::<{ object::DEVICE }, 160>());
    f[0] = query_interface as *const (); // 0x00
    f[7] = node_count as *const (); // 0x38
    f[8] = queue::create as *const (); // 0x40
    f[9] = list::create_allocator as *const (); // 0x48
    f[12] = list::create_list as *const (); // 0x60
    f[10] = pipeline::create_graphics as *const (); // 0x50
    f[11] = pipeline::create_compute as *const (); // 0x58
    f[13] = check_feature_support as *const (); // 0x68
    f[14] = descriptor::create_heap as *const (); // 0x70
    f[15] = descriptor::increment_size as *const (); // 0x78
    f[16] = root::create as *const (); // 0x80
    f[17] = descriptor::create_cbv as *const (); // 0x88
    f[18] = descriptor::create_srv as *const (); // 0x90
    f[19] = descriptor::create_uav as *const (); // 0x98
    f[20] = descriptor::create_rtv as *const (); // 0xa0
    f[21] = descriptor::create_dsv as *const (); // 0xa8
    f[22] = descriptor::create_sampler as *const (); // 0xb0
    f[23] = descriptor::copy as *const (); // 0xb8
    f[24] = descriptor::copy_simple as *const (); // 0xc0
    f[25] = resource::allocation_info as *const (); // 0xc8
    f[26] = resource::custom_heap_properties as *const (); // 0xd0
    f[27] = resource::create_committed as *const (); // 0xd8
    f[28] = resource::create_heap as *const (); // 0xe0
    f[29] = resource::create_placed as *const (); // 0xe8
    f[36] = fence::create as *const (); // 0x120
    f[37] = removed_reason as *const (); // 0x128
    f[38] = resource::copyable_footprints as *const (); // 0x130
    f[39] = query::create as *const (); // 0x138
    f[41] = signature::create as *const (); // 0x148
    f[48] = queue::create_x as *const (); // 0x180
    f[57] = unknown_pipeline::<0x1c8> as *const (); // 0x1c8
    f[61] = descriptor::create_sampler_x as *const (); // 0x1e8
    f[62] = pipeline::create_compute_x as *const (); // 0x1f0
    #[cfg(windows)]
    {
        f[67] = fspx_compute as *const (); // 0x218
    }
    #[cfg(not(windows))]
    {
        f[67] = unknown_pipeline::<0x218> as *const (); // 0x218
    }
    f[69] = object::ignore as *const (); // 0x228 debug error filter
    f[70] = descriptor::create_placed_srv as *const (); // 0x230
    f[71] = descriptor::create_placed_uav as *const (); // 0x238
    f[73] = list::create_list_x as *const (); // 0x248
    f[74] = resource::register_page_pool as *const (); // 0x250
    f[75] = resource::unregister_page_pool as *const (); // 0x258
    // CreateCommittedResourceX: its description is PC's plus DCC options,
    // which we have no use for (the AMD upscaler's, on Series S).
    f[76] = resource::create_committed as *const (); // 0x260
    f[78] = frame::set_interval as *const (); // 0x270
    f[79] = frame::schedule as *const (); // 0x278
    f[80] = frame::wait as *const (); // 0x280
    f[81] = frame::statistics as *const (); // 0x288
    f[86] = pipeline::create_stream as *const (); // 0x2b0
    f[108] = resource::allocation_info2 as *const (); // 0x360
    f[127] = resource::create_committed3 as *const (); // 0x3f8
    f[133] = resource::create_at_address as *const (); // 0x428
    Table(f)
};

#[cfg(test)]
mod tests {

    /// A 0x218 description of console shader parts (register packet,
    /// pipeline metadata, GFX10 code, program metadata) becomes an FSPX
    /// package the translator takes; a packet of another size is refused.
    #[cfg(windows)]
    /// `VICTORY_PIPELINE_PARTS=<folder> cargo test -p victory-gpu --lib
    /// dumped_compute_parts -- --ignored --nocapture`: the shader hash and
    /// translation of each 0x218 call dumped there (game data: nothing of
    /// it is kept).
    #[cfg(windows)]
    #[test]
    #[ignore = "needs VICTORY_PIPELINE_PARTS dumps"]
    fn dumped_compute_parts() {
        let dir = std::path::PathBuf::from(std::env::var_os("VICTORY_PIPELINE_PARTS").expect("VICTORY_PIPELINE_PARTS"));
        for call in 1..=16 {
            let Ok(index) = std::fs::read_to_string(dir.join(format!("0x218-{call}-words.txt"))) else {
                continue;
            };
            let words: Vec<u64> = index
                .lines()
                .filter_map(|l| u64::from_str_radix(l.split_whitespace().nth(1)?.trim_start_matches("0x"), 16).ok())
                .collect();
            let package = super::fspx_package_from(&words, |n| std::fs::read(dir.join(format!("0x218-{call}-{n}.bin"))).ok());
            match package {
                Ok(p) => {
                    let container = victory_shader::dxbc::build(&[(victory_shader::FourCC::ACCC, &p)]);
                    let hash = blake3::hash(&container).to_hex()[..16].to_owned();
                    let done = crate::pipeline::translate_for_test(&container);
                    println!("call {call}: shader {hash}: {}", done.err().unwrap_or_else(|| "translates".into()));
                }
                Err(why) => println!("call {call}: {why}"),
            }
        }
    }

    #[test]
    fn console_shader_parts_make_a_compute_package() {
        let mut packet = [0u8; 0x1c];
        packet[0x0c..0x12].copy_from_slice(&[64, 0, 1, 0, 1, 0]); // 64x1x1
        packet[0x12] = 0x10; // wave32
        let pipeline_meta = [0u8; 0x14];
        let code: Vec<u8> = 0xBF81_0000u32.to_le_bytes().to_vec(); // s_endpgm
        // u32 0x403, u32 size - 0x14, u32 code dwords, u64 0, u8 0x40,
        // first user-data dword, record count, 0; then the hash record.
        let mut meta = Vec::new();
        for v in [0x403u32, 0x18 + 32 - 0x14, 1] {
            meta.extend_from_slice(&v.to_le_bytes());
        }
        meta.extend_from_slice(&[0; 8]);
        meta.extend_from_slice(&[0x40, 0, 0, 0]);
        let mut hash = [0u8; 32];
        hash[0] = 0x43;
        meta.extend_from_slice(&hash);
        let ptr = |b: &[u8]| b.as_ptr() as u64;
        let len = |b: &[u8]| b.len() as u64;
        let mut words = vec![
            0x1234,
            ptr(&packet),
            len(&packet),
            ptr(&pipeline_meta),
            len(&pipeline_meta),
            ptr(&code),
            len(&code),
            ptr(&meta),
            len(&meta),
        ];
        let package = super::fspx_package(&words).expect("a package");
        let native = victory_shader::native::fspx_program(&package).unwrap();
        assert!(!native.wave64);
        assert_eq!(native.code, code);
        let container = victory_shader::dxbc::build(&[(victory_shader::FourCC::ACCC, &package)]);
        assert!(victory_shader::emit::translate(&container).is_ok());
        words[2] = 0x20;
        assert!(super::fspx_package(&words).is_err());
    }
    use super::*;
    use crate::object::slot;

    /// What `pipeline::pieces` answers is counted per kind: a made pipeline
    /// gives the title its answer, a refusal gives none and adds to the count.
    #[cfg(windows)]
    #[test]
    fn pieces_are_counted_by_kind() {
        use std::sync::atomic::Ordering::Relaxed;
        let before = [0, 1].map(|k| (PIECES_MADE[k].load(Relaxed), PIECES_REFUSED[k].load(Relaxed)));
        assert_eq!(pieces_counted(0x218, Ok(S_OK)).0, Some(S_OK));
        let (answer, refused) = pieces_counted(0x1c8, Err("a test refusal"));
        assert_eq!(answer, None);
        assert!(refused > before[1].1);
        let (_, again) = pieces_counted(0x1c8, Err("a test refusal"));
        assert!(again > refused);
        assert!(PIECES_MADE[0].load(Relaxed) > before[0].0);
        assert!(PIECES_REFUSED[0].load(Relaxed) >= before[0].1);
    }

    fn create_as(iid: &Iid) -> (HRESULT, This) {
        let version = CHECKED_VERSION;
        let mut device = std::ptr::null();
        let hr = create(std::ptr::null(), &version, iid, &mut device);
        (hr, device)
    }

    #[test]
    fn creation_hands_out_the_device() {
        let (hr, device) = create_as(&IID);
        assert_eq!(hr, S_OK);
        assert_eq!(device, super::device());
        // The title tests byte 0x18 before inlining a device call.
        // SAFETY: the device is 0x58 bytes.
        assert_ne!(unsafe { device.cast::<u8>().add(0x18).read() }, 0);
        assert_eq!(create_as(&[0; 16]).0, E_NOINTERFACE);
        assert_eq!(
            slot::<extern "system" fn(This) -> u32>(device, 0x38)(device),
            1
        );
        let missing = slot::<extern "system" fn() -> HRESULT>(device, 0xf0);
        assert_eq!(missing(), E_NOTIMPL);
    }

    #[test]
    fn newer_device_levels_are_the_same_device() {
        // ID3D12Device11, as the title asks for it.
        let (hr, device) = create_as(&LEVEL_IIDS[8]);
        assert_eq!((hr, device), (S_OK, super::device()));
        let mut same = std::ptr::null();
        assert_eq!(query_interface(device, &LEVEL_IIDS[4], &mut same), S_OK);
        assert_eq!(same, device);
        // A Device8 method we have not written fails without crashing.
        let missing = slot::<extern "system" fn() -> HRESULT>(device, 0x3a0);
        assert_eq!(missing(), E_NOTIMPL);
    }

    /// A device child, and the DXGI device, hand out the device as any
    /// interface the device itself answers to.
    #[test]
    fn the_device_is_found_at_every_level_through_others() {
        type Get = extern "system" fn(This, *const Iid, *mut This) -> HRESULT;
        let fence_iid = &crate::fence::FENCE_IIDS[0];
        let mut fence = std::ptr::null();
        assert_eq!(
            crate::fence::create(std::ptr::null(), 0, 0, fence_iid, &mut fence),
            S_OK
        );
        let get_device = slot::<Get>(fence, 0x38);
        let dxgi = dxgi::device();
        let query = slot::<Get>(dxgi, 0);
        for iid in std::iter::once(&IID).chain(&LEVEL_IIDS) {
            let mut found = std::ptr::null();
            assert_eq!(get_device(fence, iid, &mut found), S_OK, "{iid:02x?}");
            assert_eq!(found, device());
            let mut found = std::ptr::null();
            assert_eq!(query(dxgi, iid, &mut found), S_OK, "{iid:02x?}");
            assert_eq!(found, device());
        }
        // What the device is not, it is not through them either.
        let mut found = device();
        assert_eq!(get_device(fence, fence_iid, &mut found), E_NOINTERFACE);
        assert!(found.is_null());
        slot::<extern "system" fn(This) -> u32>(fence, 0x10)(fence);
    }

    /// The host's: a fence's `GetDevice` for `ID3D12Device5`.
    #[cfg(windows)]
    #[test]
    fn the_hosts_children_hand_out_newer_device_levels() {
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_FENCE_FLAG_NONE, ID3D12Device5, ID3D12Fence,
        };
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        // SAFETY: plain calls on the host device and its fence.
        unsafe {
            let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let mut device: Option<ID3D12Device5> = None;
            assert!(fence.GetDevice(&mut device).is_ok());
            assert!(device.is_some());
        }
    }

    #[test]
    fn virtual_memory_configuration_reports_user_space() {
        let mut config = VirtualMemory {
            flags: 0,
            page_table_pages: 7,
            preserved_bytes: 0,
            lowest: 0,
            highest: 0,
        };
        assert_eq!(configure_virtual_memory(&mut config), S_OK);
        assert!(0 < config.lowest && config.lowest < config.highest);
        let heap = Box::new(0u8);
        assert!((config.lowest..=config.highest).contains(&(&raw const *heap as u64)));
        assert_eq!(configure_virtual_memory(std::ptr::null_mut()), E_INVALIDARG);
    }

    #[test]
    fn feature_levels_pick_the_highest_supported() {
        type Check = extern "system" fn(This, u32, *mut c_void, u32) -> HRESULT;
        let device = device();
        let check = slot::<Check>(device, 0x68);
        let query = |levels: &[u32], size| {
            let mut query = FeatureLevels {
                count: levels.len() as u32,
                requested: levels.as_ptr(),
                highest: 0,
            };
            let hr = check(device, 2, (&raw mut query).cast(), size);
            (hr, query.highest)
        };
        let levels = [0xb000, 0xb100, 0xc000, 0xc100, 0xd000];
        assert_eq!(query(&levels, 0x18), (S_OK, 0xc100));
        assert_eq!(query(&levels, 0x10).0, E_INVALIDARG);
        assert_eq!(query(&levels[4..], 0x18).0, UNSUPPORTED);
    }
}
