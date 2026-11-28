//! Buffers of 64 KiB made ahead of the title's need for them (fox2/kem
//! `ahead.rs`, 2be0a9f6).
//!
//! Every title buffer gets a host copy rounded up to 64 KiB
//! (`crate::shadow`), and with `VICTORY_CARD_BUFFERS` a big one gets a second
//! side in the card's memory. Making one takes about 0.4 ms (a committed
//! resource, made resident and mapped), and the title asks for thousands in
//! the frame a scene starts in: in kem's run full1 the first frame with a 3D
//! scene made 3,450 pairs and stood 2.8 s of its 4 s over them alone, and
//! while a scene streams in about a thousand a second are made by the threads
//! a frame waits for.
//!
//! `VICTORY_BUFFERS_AHEAD=<n>` (0, off, by default; fox2 and kem use 4096): a
//! thread below normal priority makes `n` while the title shows its logos and
//! keeps at most 1024 in store afterwards. A buffer taken from here is what
//! [`crate::host::Host::shared_buffer`] or [`crate::host::Host::uav_buffer`]
//! would have made then: new (zeroed by the system), resident, mapped.
//!
//! Started by the first title buffer that gets a host copy (`shadow`), not by
//! the first buffer of ours: the tools make such buffers too, and `victory
//! warm` starts a process for every 40 pipelines. Buffers on the card are made
//! ahead only once a title buffer of 64 KiB has asked for a card side (with
//! our card limits, 1 MiB and up by default, none does), so that the store
//! takes none of the card's memory for nothing.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

/// The size of the buffers made ahead: what a title buffer of up to 64 KiB is rounded to.
pub(crate) const SIZE: u64 = 1 << 16;

/// Kept in store once the first lot is made.
const KEPT: usize = 1024;

/// A buffer the CPU maps, and where.
struct Shared(ID3D12Resource, usize);

// SAFETY: D3D12 objects are free-threaded; the address is of the buffer's own
// mapping, which lives as long as it does.
unsafe impl Send for Shared {}

struct Card(ID3D12Resource);

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Card {}

static SHARED: Mutex<Vec<Shared>> = Mutex::new(Vec::new());
static CARD: Mutex<Vec<Card>> = Mutex::new(Vec::new());
/// Whether a title buffer of [`SIZE`] has asked for a side on the card.
static CARD_WANTED: AtomicBool = AtomicBool::new(false);
/// Taken from the store: buffers the CPU maps, buffers on the card.
static TAKEN: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];

/// `VICTORY_BUFFERS_AHEAD`: how many are made at first (0: none, as before).
fn first() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("VICTORY_BUFFERS_AHEAD").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0).min(16384)
    })
}

/// Starts the thread that makes the buffers, once (a title buffer got a host
/// copy). Nothing with the switch off.
pub(crate) fn start() {
    if first() == 0 {
        return;
    }
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        if std::thread::Builder::new().name("victory-ahead".into()).spawn(fill).is_err() {
            tracing::warn!("no thread for the buffers made ahead: each is made when it is asked for");
        }
    });
}

/// A buffer of [`SIZE`] the CPU maps, if one is in store.
pub(crate) fn shared() -> Option<(ID3D12Resource, *mut u8)> {
    if first() == 0 {
        return None;
    }
    let made = SHARED.lock().unwrap_or_else(|e| e.into_inner()).pop()?;
    TAKEN[0].fetch_add(1, Ordering::Relaxed);
    Some((made.0, made.1 as *mut u8))
}

/// A buffer of [`SIZE`] in the card's memory, if one is in store. Asking says
/// that title buffers of that size get such a side, so they are made ahead
/// from now on.
pub(crate) fn card() -> Option<ID3D12Resource> {
    if first() == 0 {
        return None;
    }
    CARD_WANTED.store(true, Ordering::Relaxed);
    start();
    let made = CARD.lock().unwrap_or_else(|e| e.into_inner()).pop()?;
    TAKEN[1].fetch_add(1, Ordering::Relaxed);
    Some(made.0)
}

fn fill() {
    {
        use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
        // SAFETY: this thread's own priority.
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        }
    }
    // (The first buffer may be asked for while the host is still being set up.)
    let mut waited = 0;
    let host = loop {
        if let Some(host) = crate::host::host() {
            break host;
        }
        waited += 1;
        if waited > 1200 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let began = std::time::Instant::now();
    let mut want = first();
    let mut said = false;
    tracing::info!(want, "buffers of 64 KiB being made ahead (VICTORY_BUFFERS_AHEAD)");
    loop {
        let shared = SHARED.lock().unwrap_or_else(|e| e.into_inner()).len();
        let card = CARD.lock().unwrap_or_else(|e| e.into_inner()).len();
        let card_wanted = CARD_WANTED.load(Ordering::Relaxed);
        // On the card only while it has room to spare: a store there must not
        // take what textures need (seven tenths of the budget; the title's
        // own copies stop at eight).
        let card_room =
            card_wanted && host.video_memory().is_none_or(|[budget, used, ..]| used + SIZE <= budget / 100 * 70);
        let (more_shared, more_card) = (shared < want, card < want && card_room);
        if !more_shared && !more_card {
            if !said && shared >= want {
                said = true;
                tracing::info!(
                    "buffers of 64 KiB made ahead (VICTORY_BUFFERS_AHEAD={}): {} the CPU maps, {} on the card, in store {:.1} s after \
                     the first title buffer got its copy; taken meanwhile {} and {}; from now on {} are kept",
                    first(),
                    shared,
                    card,
                    began.elapsed().as_secs_f64(),
                    TAKEN[0].load(Ordering::Relaxed),
                    TAKEN[1].load(Ordering::Relaxed),
                    first().min(KEPT)
                );
                want = first().min(KEPT);
            }
            std::thread::sleep(std::time::Duration::from_millis(if said { 20 } else { 50 }));
            continue;
        }
        let mut got = false;
        if more_shared && let Some((buffer, data)) = host.shared_buffer_now(SIZE) {
            SHARED.lock().unwrap_or_else(|e| e.into_inner()).push(Shared(buffer, data as usize));
            got = true;
        }
        if more_card && let Some(buffer) = host.uav_buffer(SIZE) {
            CARD.lock().unwrap_or_else(|e| e.into_inner()).push(Card(buffer));
            got = true;
        }
        if !got {
            // (Refused: no memory for them now. Not again at once.)
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }
}
