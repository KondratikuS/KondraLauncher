//! Host pipelines are made by workers, not by the title thread that first
//! records a draw with them. Translating a shader and the host driver's
//! compile take from milliseconds to seconds each (structurisation of the
//! biggest compute programs ~0.4 s, some driver compiles 3.4 s), and
//! the title's first world frame wants over 1,200 new pipelines: made
//! on its recording threads, that frame took more than 30 s and the
//! title's GPU watchdog ended the run (decision 0007, "Pipelines made off
//! the title's threads").
//!
//! A first use queues the pipeline and waits for it within a budget per
//! frame, so the cheap ones (menus, one-off passes such as a colour-grading
//! bake) are there at once as before; past the budget a draw or dispatch
//! whose pipeline is not ready is dropped, as an untranslated one is.
//!
//! The default budget is half a second per title frame. A pass the title
//! runs only once and whose pipeline takes longer is lost. Passes over the
//! screen (no vertex input, no depth) have workers and a longer budget of
//! their own ([`screen_budget`]): the title fills its lighting tables with
//! such draws once, at the world's first frame, and behind a world's worth of
//! pipelines they were dropped; that run had no lamps and no diffuse light to
//! its end (run textures-d2, the first after a new translation; Belobug
//! 18e57db8 found the same).
//! Persistent initialization producers are started at creation and finished
//! before their first dispatch, outside that frame budget: a missed head
//! blendshape mapping leaves subsequent head skinning without its inputs.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::Shader;
use super::host::{GraphicsState, HostPipeline};

/// What a host pipeline is made from, and the host pipeline once made.
pub(crate) struct Pending {
    shaders: Vec<Arc<Shader>>,
    pub(crate) graphics: Option<Box<GraphicsState>>,
    queue_state: AtomicU8,
    /// Taken by a worker from [`Queue::slow`].
    was_slow: AtomicBool,
    made: OnceLock<Option<HostPipeline>>,
    /// A thread is making it ([`Pending::make_with`]); others wait for `made`
    /// or `failed` instead of making it too.
    building: AtomicBool,
    /// Its making ended the thread making it twice ([`reap`], [`rescue`]):
    /// `made` is then never set, and no one waits for it.
    failed: AtomicBool,
    /// Made again on a thread with [`RESCUE_STACK`] after its worker ended ([`rescue`]).
    rescued: AtomicBool,
    /// When its making began ([`Pending::make`]), for [`wait`].
    began: OnceLock<Instant>,
    /// What identifies it across runs (shader containers and state), and
    /// whether a draw or dispatch has requested it yet.
    key: String,
    used: AtomicBool,
    /// Report the first request that outlived its frame's compile budget.
    reported_pending: AtomicBool,
    /// Distinguishes work created during loading from first-use creation.
    created_at: Instant,
    /// A pass over the screen ([`GraphicsState::screen_pass`]) or a confirmed
    /// opening-scene / bake producer that must never sit behind cold RT shaders.
    screen: bool,
    /// Confirmed first-scene / bake producer prepared early even on a cold cache.
    scene_input: bool,
    /// One-time data initialization must finish before its first dispatch.
    required_initialization: bool,
    /// Why this pipeline is intentionally skipped (e.g. RT resolve without BVH).
    left_out: Option<&'static str>,
    /// A compute program big enough that the host driver takes seconds to
    /// compile it ([`big_bytes`]; only [`small_first`] looks at it), and
    /// whether a worker took it as one ([`Queue::big_now`]).
    big: bool,
    was_big: AtomicBool,
    /// When a draw or dispatch first asked for it ([`stamp`]; 0: none has),
    /// and when it was put on a requested list (0: it was not). Both for
    /// [`skip_wait`] (`VICTORY_PIPELINE_WAIT_ONCE`).
    asked_ms: AtomicU64,
    queued_ms: AtomicU64,
    /// The frame a draw first waited for it, plus one; 0: never waited
    /// ([`wait_again_budget`]).
    first_wait: AtomicU64,
}

/// Whether a compute shader of the pipeline carries `name`, a pipeline from
/// pieces by the book's record of its program (`Shader::has_name`).
fn named(shaders: &[Arc<Shader>], name: &[u8]) -> bool {
    shaders.iter().any(|s| s.stage == "compute" && s.has_name(name))
}

/// This producer writes head mappings retained for the run. Losing its first
/// dispatch leaves later skinning reading uninitialized data even after the
/// compiler queue has drained.
fn required_initialization(shaders: &[Arc<Shader>]) -> bool {
    named(shaders, b"CS_ComputeBlendshapeMappings")
}

fn left_out(shaders: &[Arc<Shader>]) -> Option<&'static str> {
    static SKIP_RT_RESOLVE: OnceLock<bool> = OnceLock::new();
    let skip_rt = *SKIP_RT_RESOLVE.get_or_init(|| {
        let builder = std::env::var_os("VICTORY_BVH_BUILDER").is_some_and(|v| v == "1");
        if builder {
            return false;
        }
        // Without BVH, ~1,000 CS_RaytracingResolve shaders shade no hits while
        // clogging the cold compiler queue; skip unless VICTORY_RT_RESOLVE=1.
        std::env::var_os("VICTORY_RT_RESOLVE").is_none_or(|v| v == "0")
    });
    if skip_rt && named(shaders, b"CS_RaytracingResolve") {
        return Some("shades ray-tracing hits without BVH, left out");
    }
    static SKIP_ACTIVATE_RAYS: OnceLock<bool> = OnceLock::new();
    let skip_activate = *SKIP_ACTIVATE_RAYS.get_or_init(|| {
        let builder = std::env::var_os("VICTORY_BVH_BUILDER").is_some_and(|v| v == "1");
        if builder {
            return std::env::var_os("VICTORY_ACTIVATE_RAYS").is_some_and(|v| v == "0");
        }
        std::env::var_os("VICTORY_ACTIVATE_RAYS").is_none_or(|v| v == "0")
    });
    if skip_activate && named(shaders, b"CS_ScreenProbes_ActivateRays") {
        return Some("ray activation shader without BVH, left out");
    }
    None
}

/// Confirmed first-scene producers. Prepare these at creation even on a cold
/// launch so cutscene lighting, tiling, and bakes never miss their first frame.
/// The hashes are the title's own containers'; `Shader::is` also matches a
/// pipeline made from pieces of the same program.
fn scene_input(shaders: &[Arc<Shader>]) -> bool {
    const SCENE_INPUT: [&str; 6] = [
        "970c4fbb3b017c0e",
        "068c90badc86f1fd",
        "e4a7e088c7780ce8",
        "ebe4e53f031f5249",
        "2cc4c197ee29e291",
        "369cbe906ea72764",
    ];
    shaders.iter().any(|s| {
        SCENE_INPUT
            .iter()
            .chain(crate::draw::BAKE_PIXEL_SHADERS.iter())
            .any(|h| s.is(h))
    })
}

// SAFETY: D3D12 objects are free-threaded; the graphics state (whose input
// elements point into its own names) is only read after creation.
unsafe impl Send for Pending {}
// SAFETY: as above.
unsafe impl Sync for Pending {}

impl Pending {
    pub(crate) fn new(shaders: Vec<Arc<Shader>>, graphics: Option<Box<GraphicsState>>) -> Pending {
        let mut key = blake3::Hasher::new();
        for s in &shaders {
            key.update(s.stage.as_bytes());
            key.update(s.hash.as_bytes());
        }
        key.update(graphics.as_ref().map(|g| g.describe()).unwrap_or_default().as_bytes());
        let required_initialization = required_initialization(&shaders);
        let scene_input = required_initialization || scene_input(&shaders);
        let screen = (graphics.as_ref().is_some_and(|g| g.screen_pass())
            && shaders.iter().all(|s| s.stage != "mesh"))
            || scene_input;
        let key = key.finalize().to_hex()[..32].to_owned();
        let refused = left_out(&shaders).is_none() && super::library::refused(&key);
        let left_out = left_out(&shaders).or(refused.then_some("its making ended a thread in an earlier run, left out"));
        let big = matches!(&shaders[..], [s] if s.stage == "compute" && s.container.len() >= big_bytes());
        let pending = Pending {
            big,
            was_big: AtomicBool::new(false),
            asked_ms: AtomicU64::new(0),
            queued_ms: AtomicU64::new(0),
            screen,
            scene_input,
            required_initialization,
            left_out,
            shaders,
            graphics,
            queue_state: AtomicU8::new(NOT_QUEUED),
            was_slow: AtomicBool::new(false),
            made: OnceLock::new(),
            building: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            rescued: AtomicBool::new(false),
            began: OnceLock::new(),
            key,
            used: AtomicBool::new(false),
            reported_pending: AtomicBool::new(false),
            created_at: Instant::now(),
            first_wait: AtomicU64::new(0),
        };
        if refused {
            static SAID: Mutex<Option<std::collections::HashSet<String>>> = Mutex::new(None);
            if SAID.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default().insert(pending.key.clone()) {
                pending.say_refused();
            }
        }
        pending
    }

    /// Says, once a pipeline, that it is left out for having ended a thread.
    fn say_refused(&self) {
        tracing::info!(
            pipeline = %hashes(self),
            names = ?names(self),
            key = %self.key,
            "a pipeline left out: making it ended a thread in an earlier run (VICTORY_REFUSED_RETRY=1: tried again)"
        );
    }

    pub(super) fn key(&self) -> &str {
        &self.key
    }

    fn make(&self) {
        let _ = self.began.set(Instant::now());
        self.make_with(|| {
            let began = Instant::now();
            let made = HostPipeline::new(&self.shaders, self.graphics.as_deref());
            super::library::note_time(&self.key, began.elapsed().as_millis() as u64);
            made
        });
    }

    /// Makes it with `build` unless made, or waits for the thread making it until it is made
    /// or given up ([`reap`]). Not inside `made`'s initialisation: a thread that ends while
    /// making a pipeline (a stack overflow in vkd3d-proton under Wine ends it without
    /// unwinding) would hold that for good, and every later caller (a dispatch waiting for
    /// its compute pipeline, on the title's own thread) would wait for ever.
    ///
    /// A panic in `build` (a translator gap, an unexpected shader form) is a pipeline
    /// refused: it completes this queue entry and wakes its waiters, and the worker goes on
    /// (tnv 4f5ae578, fx 46da5eec #1353); counted in [`PANICKED`].
    fn make_with(&self, build: impl FnOnce() -> Option<HostPipeline>) {
        if self.made.get().is_none() {
            if self.building.swap(true, Ordering::AcqRel) {
                let (lock, done) = &DONE;
                let mut asked = Instant::now();
                while self.made.get().is_none() && !self.failed.load(Ordering::Acquire) {
                    {
                        let held = lock.lock().unwrap_or_else(|e| e.into_inner());
                        if self.made.get().is_some() || self.failed.load(Ordering::Acquire) {
                            break;
                        }
                        // (timed: a notification may come between the test and the wait)
                        let _ = done.wait_timeout(held, Duration::from_millis(50));
                    }
                    // Whether the thread making it ended is asked here too: with no frame
                    // budget (`VICTORY_PIPELINE_WAIT_MS=0`) `wait` never asks, and a dispatch
                    // waiting for its compute pipeline would wait for ever. Outside `DONE`,
                    // which `give_up` takes.
                    if asked.elapsed() >= Duration::from_secs(1) {
                        reap();
                        asked = Instant::now();
                    }
                }
                return;
            }
            // A failed translation must complete this queue entry and wake its waiters.
            let made = match catch_unwind(AssertUnwindSafe(build)) {
                Ok(pipeline) => pipeline,
                Err(e) => {
                    let why = e
                        .downcast_ref::<&str>()
                        .map(|s| s.to_string())
                        .or_else(|| e.downcast_ref::<String>().cloned())
                        .unwrap_or_default();
                    PANICKED.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(shaders = ?self.shaders, why, "host pipeline build panicked: refused");
                    None
                }
            };
            let _ = self.made.set(made);
        }
        let (lock, done) = &DONE;
        let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
        done.notify_all();
    }
}

/// Explain a missing host pipeline, including passes skipped before queueing.
/// A completed host pipeline has no missing reason.
pub(crate) fn missing(p: &Pending) -> Option<String> {
    // Left out on purpose: never made, and not "being made" (which is how
    // the ray-tracing resolve dispatches showed, ~600 a frame, 29.11).
    if let Some(why) = p.left_out {
        return Some(why.into());
    }
    match p.made.get() {
        Some(Some(_)) => None,
        None => Some("being made".into()),
        Some(None) => {
            let failed: Vec<String> = p
                .shaders
                .iter()
                .filter(|s| matches!(s.translated.get(), Some(None)))
                .map(|s| format!("{} {}", s.stage, s.hash))
                .collect();
            Some(if failed.is_empty() {
                format!("refused {:?}", p.shaders)
            } else {
                failed.join(" + ")
            })
        }
    }
}

/// The hashes of the shaders `p` is made of.
pub(crate) fn hashes(p: &Pending) -> String {
    let hashes: Vec<&str> = p.shaders.iter().map(|s| s.hash.as_str()).collect();
    hashes.join("+")
}

/// Signalled whenever a worker has made a pipeline.
static DONE: (Mutex<()>, Condvar) = (Mutex::new(()), Condvar::new());

/// Pipeline builds that panicked (each refused), since the start.
pub(crate) static PANICKED: AtomicU64 = AtomicU64::new(0);

/// The stack of a thread that makes host pipelines: Rust's default 2 MB is
/// too small for the driver's compiler (NVIDIA's overflowed it, and the
/// pipeline came out refused with E_OUTOFMEMORY 0x8007000E: marv#966), and
/// vkd3d-proton converts DXIL recursively. Unset:
/// [`victory_shader::emit::PIPELINE_STACK`] (reserved, committed as used);
/// `VICTORY_PIPELINE_STACK_MB=<n>` (2 to 4096) sets it.
pub(crate) fn stack_bytes() -> usize {
    static BYTES: OnceLock<usize> = OnceLock::new();
    *BYTES.get_or_init(|| {
        stack_mb(std::env::var("VICTORY_PIPELINE_STACK_MB").ok().and_then(|v| v.trim().parse().ok()))
            .map_or(victory_shader::emit::PIPELINE_STACK, |mb| mb << 20)
    })
}

fn stack_mb(asked: Option<usize>) -> Option<usize> {
    asked.map(|mb| mb.clamp(2, 4096))
}

/// Waiting allowed per title frame, over all threads.
fn wait_budget() -> Duration {
    static BUDGET: OnceLock<Duration> = OnceLock::new();
    *BUDGET.get_or_init(|| {
        let millis = std::env::var("VICTORY_PIPELINE_WAIT_MS")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(500);
        tracing::info!(millis, "host pipeline wait budget per frame");
        Duration::from_millis(millis)
    })
}

/// As [`wait_budget`], for passes over the screen (`VICTORY_SCREEN_WAIT_MS`,
/// 10 s; 0: like the others). Below the title's 30 s watchdog.
fn screen_budget() -> Duration {
    static BUDGET: OnceLock<Duration> = OnceLock::new();
    *BUDGET.get_or_init(|| {
        let millis = std::env::var("VICTORY_SCREEN_WAIT_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(10_000);
        Duration::from_millis(millis)
    })
}

/// What a pipeline still being made may take of a frame's budget after the
/// first frame that waited for it (`VICTORY_PIPELINE_WAIT_AGAIN_MS`; unset:
/// [`wait_budget`] every frame, as before). The budget is a frame's, so one
/// 3.4 s compile cost about seven frames of half a second each; with this a
/// draw whose pipeline is not made by then is dropped sooner (it pops in
/// later) instead of holding up each frame. Not for passes over the screen.
fn wait_again_budget() -> Option<Duration> {
    static BUDGET: OnceLock<Option<Duration>> = OnceLock::new();
    *BUDGET.get_or_init(|| {
        let millis = std::env::var("VICTORY_PIPELINE_WAIT_AGAIN_MS").ok()?.trim().parse::<u64>().ok()?;
        tracing::info!(millis, "host pipeline wait budget after its first frame");
        Some(Duration::from_millis(millis))
    })
}

/// The most a pipeline may wait in frame `frame`: `full` in the first frame
/// that waited for it (`first_wait` is that frame plus one, 0 if none),
/// `again` in later ones.
fn budget_for(first_wait: u64, frame: u64, full: Duration, again: Option<Duration>) -> Duration {
    if first_wait == 0 || first_wait == frame.wrapping_add(1) {
        full
    } else {
        again.unwrap_or(full)
    }
}

/// Whether passes over the screen go before the others.
fn screens_first() -> bool {
    !screen_budget().is_zero()
}

/// Pipelines queued and not made yet.
static WAITING: AtomicU64 = AtomicU64::new(0);

/// Pipelines queued and not made yet (for the frame line).
pub(crate) fn waiting() -> u64 {
    WAITING.load(Ordering::Relaxed)
}

/// The host pipeline if it is made (or is made within the frame's budget);
/// queues it on first use.
pub(crate) fn ready(p: &Arc<Pending>) -> Option<&HostPipeline> {
    if p.left_out.is_some() || p.failed.load(Ordering::Relaxed) {
        return None;
    }
    // A still-pending pipeline was requested by the title too. Prewarm it
    // on the next launch, even if this run never got to use it.
    let first_use = !p.used.load(Ordering::Relaxed) && !p.used.swap(true, Ordering::Relaxed);
    if first_use {
        super::library::note_used(&p.key);
    }
    let age_at_request = p.made.get().is_none().then(|| p.created_at.elapsed().as_millis() as u64);
    if age_at_request.is_some() {
        // (Noted on every call until it is: beside `used` above, a second
        // thread could find `used` set and the time not yet.)
        let first = p.asked_ms.load(Ordering::Relaxed) == 0
            && p.asked_ms.compare_exchange(0, stamp(), Ordering::Relaxed, Ordering::Relaxed).is_ok();
        start(p, REQUESTED);
        if p.required_initialization || (p.graphics.is_none() && compute_waits()) {
            // OnceLock waits for a worker already compiling this pipeline,
            // or compiles it here if workers have not taken it yet. The
            // ordinary shared frame budget cannot discard a one-time write
            // or a compute dispatch.
            let began = Instant::now();
            p.make();
            let ms = began.elapsed().as_millis() as u64;
            if ms >= 500 {
                tracing::info!(
                    ms,
                    made = p.made.get().is_some_and(|m| m.is_some()),
                    shaders = ?p.shaders,
                    "a dispatch waited for its compute pipeline (VICTORY_PIPELINE_COMPUTE_WAIT=0: within the budget)"
                );
            }
        } else {
            wait(p, crate::frame::current(), first);
        }
    }
    if p.made.get().is_none() && !p.reported_pending.swap(true, Ordering::Relaxed) {
        tracing::info!(
            frame = crate::frame::current(),
            pipeline = %p.key,
            shaders = ?p.shaders,
            screen = p.screen,
            scene_input = p.scene_input,
            age_at_request_ms = age_at_request.unwrap_or(0),
            queued = WAITING.load(Ordering::Relaxed),
            "requested pipeline still compiling after its wait budget; its draw or dispatch cannot run"
        );
    }
    if first_use && p.required_initialization {
        tracing::info!(frame = crate::frame::current(), shaders = ?p.shaders,
            ready = p.made.get().is_some_and(|made| made.is_some()),
            "persistent initialization pipeline resolved before its first dispatch");
    }
    p.made.get()?.as_ref()
}

/// Whether a dispatch waits for its compute pipeline until it is made,
/// whatever the frame's budget ([`wait_budget`]); a draw still waits within
/// the budget and is dropped while its pipeline is not there.
///
/// A dropped draw is drawn again in the next frame. A dropped dispatch may
/// not be: the title runs some compute passes once, when a scene changes
/// (a buffer reset or cleared), and what they leave is read for as long as
/// the scene lasts. In the prison corridor a compute program met for the
/// first time took 4.4 s to make on a 16 GB machine; its one dispatch was
/// dropped after the half second of budget, and the windows of the room
/// before stayed blended over the whole picture for minutes (run 195).
/// A wait of seconds once (the pipeline library has it on the next run)
/// against a picture wrong until the scene ends.
/// On by default; `VICTORY_PIPELINE_COMPUTE_WAIT=0`: within the budget, as
/// before.
fn compute_waits() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_COMPUTE_WAIT").is_none_or(|v| v != "0"))
}

/// [`crate::host::now_ms`], never 0 (its first call returns 0): 0 stands for
/// "never" where these are kept.
fn stamp() -> u64 {
    crate::host::now_ms().max(1)
}

/// How long ago `then` ([`stamp`]) was; `None` for 0.
fn since(then: u64, now: u64) -> Option<Duration> {
    (then != 0).then(|| Duration::from_millis(now.saturating_sub(then)))
}

/// Why [`wait`] does not wait ([`skip_wait`]).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Skip {
    /// It was first asked for longer ago than a frame's budget.
    Old,
    /// No worker has it, and the oldest requested pipeline of its line no
    /// worker has taken has stood for longer than a frame's budget.
    Behind,
}

/// Whether a wait for a pipeline can be given up before it begins, because it
/// cannot end within `budget` (kem 27a2cc86): `in_hand` is whether a worker
/// is making it, `front` how long the oldest entry of its requested line has
/// stood there (`None`: the line is empty), `asked` how long ago it was first
/// asked for (`None`: just now).
///
/// A pipeline asked for a whole budget ago was waited for then and is still
/// not made: a wait in every later frame only holds the list. And while the
/// front of the line has stood a whole budget with no worker free for it, one
/// behind it that no worker has begun cannot be made in a budget either. A
/// burst of new pipelines on a warm cache has a young front, so its first
/// uses keep their waits; a pass the title runs once is asked for once, so
/// the rule about age cannot lose it.
fn skip_wait(in_hand: bool, front: Option<Duration>, asked: Option<Duration>, budget: Duration) -> Option<Skip> {
    if asked.is_some_and(|asked| asked > budget) {
        Some(Skip::Old)
    } else if !in_hand && front.is_some_and(|front| front > budget) {
        Some(Skip::Behind)
    } else {
        None
    }
}

/// When the oldest entry of [`Queue::requested`] and of
/// [`Queue::requested_big`] was put there ([`stamp`]; 0: empty). Written
/// under [`QUEUE`]'s lock, read by [`wait`] without it.
static FRONT_MS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// `VICTORY_PIPELINE_WAIT_ONCE=1`: a wait that cannot end within the budget
/// is not begun ([`skip_wait`]); `=count` only counts. Either says what the
/// waits were every five seconds ([`waits_said`]). Off by default.
fn wait_once() -> (bool, bool) {
    static ON: OnceLock<(bool, bool)> = OnceLock::new();
    *ON.get_or_init(|| {
        let v = std::env::var("VICTORY_PIPELINE_WAIT_ONCE").unwrap_or_default();
        let (skip, count) = (v.trim() == "1", v.trim() == "1" || v.trim() == "count");
        if count {
            tracing::info!(skip, "host pipeline waits counted (VICTORY_PIPELINE_WAIT_ONCE=1 or =count)");
        }
        (skip, count)
    })
}

/// Since the last line of [`waits_said`]: waits begun, microseconds waited,
/// waits that ended with the budget and no pipeline, waits not begun for
/// [`Skip::Old`], for [`Skip::Behind`], those of the latter that were the
/// pipeline's first use, and waits not begun for the backlog
/// ([`backlog`]).
static WAITS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// One line of [`WAITS`] at most every five seconds.
fn waits_said() {
    static SAID_MS: AtomicU64 = AtomicU64::new(0);
    let (now, last) = (stamp(), SAID_MS.load(Ordering::Relaxed));
    if now.saturating_sub(last) < 5_000
        || SAID_MS.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err()
    {
        return;
    }
    let n: Vec<u64> = WAITS.iter().map(|n| n.swap(0, Ordering::Relaxed)).collect();
    tracing::info!(
        "waits for host pipelines by draws and dispatches in the last {:.1} s: {} begun, {} ms waited in all, {} ended with \
         the budget and no pipeline; not waited for: {} first asked for longer ago than the budget, {} behind a line that \
         stood longer than the budget ({} of them a first use), {} past the backlog; {} being made \
         (VICTORY_PIPELINE_WAIT_ONCE=1 leaves those waits out, =count only counts)",
        now.saturating_sub(last) as f64 / 1e3,
        n[0],
        n[1] / 1000,
        n[2],
        n[3],
        n[4],
        n[5],
        n[6],
        waiting(),
    );
}

/// `VICTORY_PIPELINE_WAIT_BACKLOG=n` (kem 109f2c8b; unset by default): past
/// `n` pipelines queued, a draw's pipeline is not waited for at all and the
/// draw is dropped at once, as it is when the budget runs out. kem's run 5
/// spent the whole 500 ms in every frame for two minutes while 470 were
/// queued, run 10 sat at 3 fps with 600 queued. Passes over the screen keep
/// their own budget.
fn backlog() -> Option<u64> {
    static MOST: OnceLock<Option<u64>> = OnceLock::new();
    *MOST.get_or_init(|| {
        let most = std::env::var("VICTORY_PIPELINE_WAIT_BACKLOG").ok().and_then(|v| v.trim().parse::<u64>().ok());
        if let Some(most) = most {
            tracing::info!(
                most,
                "host pipelines are not waited for while more than this many are queued (VICTORY_PIPELINE_WAIT_BACKLOG)"
            );
        }
        most
    })
}

/// Makes `p` on this thread if it is not made yet (waiting for a worker
/// that is making it); whether it has a host pipeline.
pub(crate) fn now(p: &Arc<Pending>) -> bool {
    if p.left_out.is_some() || p.failed.load(Ordering::Relaxed) {
        return false;
    }
    p.make();
    p.made.get().is_some_and(|made| made.is_some())
}

/// At the title's creation of a pipeline: starts it at once if an earlier
/// run drew with it (during loading, so the world's first frames find it),
/// or if it is a confirmed opening-scene / bake producer.
pub(crate) fn early(p: &Arc<Pending>) {
    drop_test(p);
    if p.left_out.is_some() {
        return;
    }
    if !p.shaders.is_empty() && (p.scene_input || (early_list() && super::library::wanted_early(&p.key))) {
        super::library::EARLY.fetch_add(1, Ordering::Relaxed);
        start(p, if p.scene_input { REQUESTED } else { EARLY });
    }
}

/// Whether the pipelines earlier runs drew with are started when the title
/// creates them (`VICTORY_EARLY_LIST=1`, or `VICTORY_EARLY_ALL=1`), not at
/// their first draw or dispatch. Off by default: with them ready during
/// loading, a warm start drew the sky banded, without clouds or with clouds
/// in blocks on nearly every run, and with the list left out it was clean
/// with everything else warm, the library included (RTX 3050 Laptop and
/// RTX 3050 Ti Laptop, #59). It does not come down to one pipeline, so some
/// pass runs before what it reads is written when its pipeline is there at
/// once. The cost is some 20 s of slow frames while the library hands the
/// pipelines out after the world loads. The list is still kept.
fn early_list() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = ["VICTORY_EARLY_LIST", "VICTORY_EARLY_ALL"].iter().any(|v| std::env::var_os(v).is_some_and(|v| v == "1"));
        if !on {
            tracing::info!("pipelines of earlier runs are made at their first use (VICTORY_EARLY_LIST=1: when the title creates them)");
        }
        on
    })
}

/// Whether the frame's budget is one for all threads together: a thread
/// that waits takes what is left of it and gives back what it did not
/// use. Counted only when a wait had ended, the budget was one per thread:
/// each of the title's five recording threads began its first wait of a
/// frame with nothing counted yet and waited the whole half second, 2.5 s
/// of waiting in every frame in which pipelines were being made (runs
/// 34-49: "2504 ms waiting for pipelines" in each such frame).
/// On by default; `VICTORY_PIPELINE_WAIT_SHARED=0` counts as before.
fn shared_budget() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_WAIT_SHARED").is_none_or(|v| v != "0"))
}

/// Waits for `p` while frame `frame` has budget left; `first` is whether this
/// is the first time a draw or dispatch asks for it.
fn wait(p: &Pending, frame: u64, first: bool) {
    let screen = p.screen && screens_first();
    let budget = if screen { screen_budget() } else { wait_budget() };
    if budget.is_zero() {
        return;
    }
    // Not for one being made longer than that already: what takes seconds
    // ends in some later frame whatever this one waits, and every frame
    // that drew with it waited the whole budget for nothing (run merged1:
    // one pipeline 91 s in the making, 500 ms of each 684 ms frame).
    // Passes over the screen keep their budget. `VICTORY_PIPELINE_WAIT_LONG=1`:
    // waited for, as before. Asked before the budget is taken, so none of
    // it is held for nothing.
    if !screen && making_long(p) {
        return;
    }
    let (skip_on, counted) = wait_once();
    let counted = counted && !screen;
    if !screen && backlog().is_some_and(|most| WAITING.load(Ordering::Relaxed) > most) {
        if counted {
            WAITS[6].fetch_add(1, Ordering::Relaxed);
            waits_said();
        }
        return;
    }
    if !screen && (skip_on || counted) && p.made.get().is_none() {
        let now = stamp();
        let line = usize::from(p.big && small_first());
        let skip = skip_wait(
            p.queue_state.load(Ordering::Relaxed) == MAKING,
            since(FRONT_MS[line].load(Ordering::Relaxed), now),
            since(p.asked_ms.load(Ordering::Relaxed), now),
            budget,
        );
        if let Some(skip) = skip {
            if counted {
                WAITS[if skip == Skip::Old { 3 } else { 4 }].fetch_add(1, Ordering::Relaxed);
                if skip == Skip::Behind && first {
                    WAITS[5].fetch_add(1, Ordering::Relaxed);
                }
                waits_said();
            }
            if skip_on {
                return;
            }
        }
    }
    // The frame the budget belongs to, and what was waited of it (or is
    // taken by a thread waiting now); of the passes over the screen too.
    static SPENT: [Mutex<(u64, Duration)>; 2] = [const { Mutex::new((u64::MAX, Duration::ZERO)) }; 2];
    let spent_of = &SPENT[usize::from(screen)];
    let again = if screen { None } else { wait_again_budget() };
    let shared = shared_budget();
    let left = {
        let mut spent = spent_of.lock().unwrap_or_else(|e| e.into_inner());
        if spent.0 != frame {
            *spent = (frame, Duration::ZERO);
        }
        let mut left = budget.saturating_sub(spent.1);
        // Marked only when it may wait, so one dropped without waiting has
        // its full budget the next frame. Up to five recording threads may
        // wait for it at once. Only what is taken here is given back below.
        if let Some(again) = again.filter(|_| !left.is_zero()) {
            let mine = frame.wrapping_add(1);
            let first = match p.first_wait.compare_exchange(0, mine, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => mine,
                Err(first) => first,
            };
            left = left.min(budget_for(first, frame, budget, Some(again)));
        }
        if shared {
            spent.1 += left;
        }
        left
    };
    if left.is_zero() {
        return;
    }
    let started = Instant::now();
    let (lock, done) = &DONE;
    let mut held = lock.lock().unwrap_or_else(|e| e.into_inner());
    while p.made.get().is_none() && !p.failed.load(Ordering::Relaxed) {
        let rest = left.saturating_sub(started.elapsed());
        if rest.is_zero() {
            break;
        }
        held = done.wait_timeout(held, rest).unwrap_or_else(|e| e.into_inner()).0;
    }
    drop(held);
    let waited = started.elapsed().min(left);
    if counted {
        WAITS[0].fetch_add(1, Ordering::Relaxed);
        WAITS[1].fetch_add(waited.as_micros() as u64, Ordering::Relaxed);
        if p.made.get().is_none() {
            WAITS[2].fetch_add(1, Ordering::Relaxed);
        }
        waits_said();
    }
    if p.made.get().is_none() && waited >= left {
        reap();
        stalled(p, waited);
    }
    if screen && waited > Duration::from_millis(500) {
        tracing::info!(
            ms = waited.as_millis() as u64,
            made = p.made.get().is_some(),
            shaders = ?p.shaders,
            "a pass over the screen was waited for (VICTORY_SCREEN_WAIT_MS=0: dropped past half a second a frame)"
        );
    }
    {
        let mut spent = spent_of.lock().unwrap_or_else(|e| e.into_inner());
        // A frame that began meanwhile has its own budget.
        if spent.0 == frame {
            if shared {
                spent.1 = spent.1.saturating_sub(left - waited);
            } else {
                spent.1 += waited;
            }
        }
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(
        crate::copystat::C::PipelineWaitUs,
        started.elapsed().as_micros() as u64,
    );
}

/// Whether `p` has been in the making for longer than a second.
fn making_long(p: &Pending) -> bool {
    static WAIT_LONG: OnceLock<bool> = OnceLock::new();
    !*WAIT_LONG.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_WAIT_LONG").is_some_and(|v| v == "1"))
        && p.began.get().is_some_and(|t| t.elapsed() > Duration::from_secs(1))
}

const NOT_QUEUED: u8 = 0;
const EARLY: u8 = 1;
const REQUESTED: u8 = 2;
const MAKING: u8 = 3;

/// How many workers may make pipelines at once that are known to take long
/// and that no draw has asked for: a quarter of them. On a fresh cache (a
/// change of the translator or the driver) the early list begins with
/// programs that take tens of seconds each: all 16 workers were in them
/// through the whole of the title's loading, 97 pipelines made in 20 s, and
/// the first minute and a half of the world ran at 0.5 to 1.6 s a frame,
/// dropping up to 2,900 draws a frame (run shaders-1).
/// `VICTORY_PIPELINE_SLOW=0`: in the order the title creates them, as before.
fn slow_limit() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        if std::env::var_os("VICTORY_PIPELINE_SLOW").is_some_and(|v| v == "0") {
            usize::MAX
        } else {
            (worker_count(None, std::thread::available_parallelism().map_or(2, |n| n.get())) / 4).max(1)
        }
    })
}

struct Queue {
    /// Requested passes over the screen: before all others, and the only ones
    /// [`SCREEN_WORKERS`] take.
    screen: VecDeque<Arc<Pending>>,
    early: VecDeque<Arc<Pending>>,
    /// Those of the early ones known to take long, and how many of them are
    /// being made ([`slow_limit`]).
    slow: VecDeque<Arc<Pending>>,
    slow_now: usize,
    requested: VecDeque<Arc<Pending>>,
    /// With [`small_first`]: the big ones ([`Pending::big`]), requested and
    /// not, taken after the others of their kind, and how many big ones are
    /// being made ([`big_workers`]).
    requested_big: VecDeque<Arc<Pending>>,
    early_big: VecDeque<Arc<Pending>>,
    big_now: usize,
}

impl Queue {
    const fn new() -> Self {
        Self {
            screen: VecDeque::new(),
            early: VecDeque::new(),
            slow: VecDeque::new(),
            slow_now: 0,
            requested: VecDeque::new(),
            requested_big: VecDeque::new(),
            early_big: VecDeque::new(),
            big_now: 0,
        }
    }

    /// Queues an unrequested pipeline or promotes one queued at creation.
    /// Returns whether it is new to the queue, or `None` if nothing changed.
    fn push(&mut self, p: &Arc<Pending>, priority: u8) -> Option<bool> {
        self.push_with(p, priority, slow_limit() != usize::MAX && super::library::slow(&p.key), small_first())
    }

    #[cfg(test)]
    fn push_as(&mut self, p: &Arc<Pending>, priority: u8, slow: bool) -> Option<bool> {
        self.push_with(p, priority, slow, false)
    }

    /// [`Queue::push_as`]; `split`: big ones go to lists of their own
    /// ([`small_first`]).
    fn push_with(&mut self, p: &Arc<Pending>, priority: u8, slow: bool, split: bool) -> Option<bool> {
        let prev = p.queue_state.load(Ordering::Relaxed);
        if prev >= priority {
            return None;
        }
        p.queue_state.store(priority, Ordering::Relaxed);
        let big = split && p.big;
        if priority == REQUESTED && p.screen && screens_first() {
            self.screen.push_back(p.clone());
        } else if priority == REQUESTED {
            p.queued_ms.store(stamp(), Ordering::Relaxed);
            if big {
                self.requested_big.push_back(p.clone());
            } else {
                self.requested.push_back(p.clone());
            }
        } else if slow {
            self.slow.push_back(p.clone());
        } else if big {
            self.early_big.push_back(p.clone());
        } else {
            self.early.push_back(p.clone());
        }
        Some(prev == NOT_QUEUED)
    }

    fn pop(&mut self, screens_only: bool, slow_limit: usize) -> Option<Arc<Pending>> {
        self.pop_with(screens_only, slow_limit, small_first().then(big_workers))
    }

    /// [`Queue::pop`]; `big_cap`: with [`small_first`], the most big ones
    /// made at once. Passes over the screen, requested small ones, requested
    /// big ones while fewer than the cap are being made, early small ones,
    /// early big ones (the cap again), then the slow list. `None`: as before.
    fn pop_with(&mut self, screens_only: bool, slow_limit: usize, big_cap: Option<usize>) -> Option<Arc<Pending>> {
        // An early entry can have been promoted and claimed already.
        let unclaimed = |list: &mut VecDeque<Arc<Pending>>| {
            std::iter::from_fn(|| list.pop_front()).find(|p| p.queue_state.load(Ordering::Relaxed) == EARLY)
        };
        let big_ok = big_cap.is_some_and(|cap| self.big_now < cap);
        let mut p = self.screen.pop_front();
        if p.is_none() && !screens_only {
            p = self.requested.pop_front();
            if p.is_none() && big_ok {
                p = self.requested_big.pop_front();
            }
            if p.is_none() {
                p = unclaimed(&mut self.early);
            }
            if p.is_none() && big_ok {
                p = unclaimed(&mut self.early_big);
            }
            // (A slow one that is big waits for room among the big ones too.)
            if p.is_none() && self.slow_now < slow_limit {
                let fits = |p: &Arc<Pending>| big_cap.is_none() || big_ok || !p.big;
                let at = self.slow.iter().position(|p| p.queue_state.load(Ordering::Relaxed) == EARLY && fits(p));
                p = at.and_then(|at| self.slow.remove(at));
                if let Some(p) = &p {
                    p.was_slow.store(true, Ordering::Relaxed);
                    self.slow_now += 1;
                }
                // Claimed (promoted) entries in front are dropped.
                while self.slow.front().is_some_and(|p| p.queue_state.load(Ordering::Relaxed) != EARLY) {
                    self.slow.pop_front();
                }
            }
        }
        let p = p?;
        if big_cap.is_some() && p.big {
            p.was_big.store(true, Ordering::Relaxed);
            self.big_now += 1;
        }
        p.queue_state.store(MAKING, Ordering::Relaxed);
        Some(p)
    }

    /// When the oldest pipeline of each requested line no worker has taken
    /// was queued ([`FRONT_MS`]).
    fn front_ms(&self) -> [u64; 2] {
        let of = |l: &VecDeque<Arc<Pending>>| l.front().map_or(0, |p| p.queued_ms.load(Ordering::Relaxed));
        [of(&self.requested), of(&self.requested_big)]
    }

    fn note_front(&self) {
        let front = self.front_ms();
        for (at, ms) in FRONT_MS.iter().zip(front) {
            at.store(ms, Ordering::Relaxed);
        }
    }

    /// For a thread of [`slow_extras`] (kem 1f64b0b0): the first slow
    /// pipeline still unclaimed, only while nothing is requested and no pass
    /// over the screen waits. It does not count in `slow_now` and is not
    /// marked `was_slow`: the workers' own limit and places stay as they are.
    fn take_slow(&mut self) -> Option<Arc<Pending>> {
        if !self.requested.is_empty() || !self.requested_big.is_empty() || !self.screen.is_empty() {
            return None;
        }
        let p = std::iter::from_fn(|| self.slow.pop_front()).find(|p| p.queue_state.load(Ordering::Relaxed) == EARLY)?;
        p.queue_state.store(MAKING, Ordering::Relaxed);
        Some(p)
    }
}

/// Small pipelines before big compute programs, and the big ones on at most
/// [`big_workers`] workers (b8 b472495f, `VICTORY_PIPELINE_SMALL_FIRST=1`; off
/// by default).
///
/// On a cold cache the workers have more work than they can do, and most of
/// it is the driver's compiles of big compute programs: in b8's run vg2, 92
/// took 10 s or more each (1,610 s of worker time), while a graphics pipeline
/// takes about 0.3-1.4 s. In the order of the title's first uses the cheap
/// ones waited behind them: those first bound in vg2's world were made a
/// median 160-207 s later.
fn small_first() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_SMALL_FIRST").is_some_and(|v| v == "1"))
}

/// The size of a compute program's container from which it counts as big
/// ([`small_first`]): 16 KB, or `VICTORY_PIPELINE_BIG_KB`. Over b8's runs vg1
/// and vg2, programs of 16 KB or more were 228 of the 233 that the driver
/// took 5 s or more to compile (median by size: under 4 KB 0.09 s, 4-16 KB
/// 0.76 s, 16-32 KB 4.2 s, 32-64 KB 12.1 s, 64-128 KB 15.1 s).
fn big_bytes() -> usize {
    static KB: OnceLock<usize> = OnceLock::new();
    *KB.get_or_init(|| {
        std::env::var("VICTORY_PIPELINE_BIG_KB").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(16)
    }) << 10
}

/// The workers that may make big ones at once ([`small_first`]): all but 3
/// (at least 1), or `VICTORY_PIPELINE_BIG_WORKERS`.
fn big_workers() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("VICTORY_PIPELINE_BIG_WORKERS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or_else(|| pool_size().saturating_sub(3))
            .max(1)
    })
}

/// The workers [`workers`] starts (besides those for passes over the screen).
fn pool_size() -> usize {
    worker_count_for(
        std::env::var("VICTORY_PIPELINE_WORKERS").ok().and_then(|v| v.trim().parse().ok()),
        std::thread::available_parallelism().map_or(2, |n| n.get()),
        crate::residency::limited_host_ram(),
    )
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue::new());
static AVAILABLE: Condvar = Condvar::new();

/// Start or promote work for a draw without waiting behind the entire early
/// list. Queue changes and worker claims happen under the same lock.
fn start(p: &Arc<Pending>, priority: u8) {
    if p.queue_state.load(Ordering::Relaxed) >= priority {
        return;
    }
    if !workers() {
        if p.queue_state.swap(MAKING, Ordering::Relaxed) == NOT_QUEUED {
            p.make();
        }
        return;
    }
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(new) = queue.push(p, priority) {
        if new {
            PEAK.fetch_max(WAITING.fetch_add(1, Ordering::Relaxed) + 1, Ordering::Relaxed);
        }
        // (One woken could be a worker that takes passes over the screen
        // alone: it would leave the pipeline to nobody.)
        AVAILABLE.notify_all();
        queue.note_front();
    }
}

/// Workers that make passes over the screen alone, besides the others.
const SCREEN_WORKERS: usize = 2;

fn next(screens_only: bool) -> Arc<Pending> {
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if let Some(p) = queue.pop(screens_only, slow_limit()) {
            queue.note_front();
            // Nothing asked for is left: the extra threads may take slow
            // ones now ([`slow_extras`]).
            if EXTRAS.load(Ordering::Relaxed) > 0
                && queue.requested.is_empty()
                && queue.requested_big.is_empty()
                && queue.screen.is_empty()
                && !queue.slow.is_empty()
            {
                AVAILABLE.notify_all();
            }
            return p;
        }
        queue = AVAILABLE.wait(queue).unwrap_or_else(|e| e.into_inner());
    }
}

/// For a thread of [`slow_extras`]: the next slow pipeline, waited for.
fn next_slow() -> Arc<Pending> {
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if let Some(p) = queue.take_slow() {
            return p;
        }
        queue = AVAILABLE.wait(queue).unwrap_or_else(|e| e.into_inner());
    }
}

/// The threads of [`slow_extras`] that were started.
static EXTRAS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// More threads that make early pipelines known to take long (the slow
/// list), only while nothing is requested (kem 1f64b0b0,
/// `VICTORY_PIPELINE_SLOW_WORKERS=<n>`, 0 by default): at most `processors -
/// workers - 4`, none where the PC's memory is short or [`slow_limit`] puts
/// nothing on the slow list. They take nothing a draw asks for and do not
/// count in the workers' slow limit.
///
/// For a slow list that is known but not cheap in this run yet (after the
/// shaders were translated again, a driver change, or a run that ended before
/// they were made): in kem's runs four workers took slow ones while twelve
/// stood idle through menu and loading. The risk: in the world up to `n`
/// slow compiles run beside the workers.
fn slow_extras(workers: usize, processors: usize) -> usize {
    if crate::residency::limited_host_ram() || slow_limit() == usize::MAX {
        return 0;
    }
    let asked = std::env::var("VICTORY_PIPELINE_SLOW_WORKERS").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0);
    extras_for(asked, workers, processors)
}

/// `asked` extra threads, capped at the processors left after `workers`
/// and four more.
fn extras_for(asked: usize, workers: usize, processors: usize) -> usize {
    asked.min(processors.saturating_sub(workers + 4))
}

/// Whether a worker makes a pipeline a draw has asked for (or a confirmed
/// scene input) at normal priority and goes back to the lowest for the
/// others (dlss bcc9fda9, `VICTORY_PIPELINE_DEMAND_NORMAL=1`; off by
/// default). At the lowest, with the title's loading threads and our list
/// translators running, the workers were not scheduled while the title stood
/// in `wait`: dlss's switch from the menu to the world took 30 s of 0.7 s
/// frames (2,263 pipelines first bound, 607 made, 8 workers).
fn demand_normal() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_DEMAND_NORMAL").is_some_and(|v| v == "1"))
}

/// How many workers make pipelines: `asked` (`VICTORY_PIPELINE_WORKERS`, 1 to
/// 64), else two thirds of the logical processors, 2 to 16. They run below the
/// title's own threads, and a cold cache queues hundreds at once.
fn worker_count(asked: Option<usize>, processors: usize) -> usize {
    worker_count_for(asked, processors, false)
}

fn worker_count_for(asked: Option<usize>, processors: usize, limited_ram: bool) -> usize {
    match asked {
        Some(n) => n.clamp(1, 64),
        None if limited_ram => (processors * 3 / 4).clamp(2, 8),
        None => (processors * 2 / 3).clamp(2, 16),
    }
}

/// Starts the workers ([`worker_count`]) on first use.
fn workers() -> bool {
    static RUNNING: OnceLock<bool> = OnceLock::new();
    *RUNNING.get_or_init(|| {
        let mut running = false;
        let workers = pool_size();
        let stack_mb = stack_bytes() >> 20;
        tracing::info!(workers, stack_mb, "pipeline workers (VICTORY_PIPELINE_STACK_MB)");
        if small_first() {
            tracing::info!(
                workers,
                big_workers = big_workers(),
                big_kb = big_bytes() >> 10,
                "host pipelines: small ones first, big compute programs on at most big_workers workers (VICTORY_PIPELINE_SMALL_FIRST=1)"
            );
        }
        if demand_normal() {
            tracing::info!("pipeline workers make requested pipelines at normal priority (VICTORY_PIPELINE_DEMAND_NORMAL=1)");
        }
        let screens = if screens_first() { SCREEN_WORKERS } else { 0 };
        WORKERS.store(workers, Ordering::Relaxed);
        for i in 0..workers + screens {
            running |= spawn_worker(i);
        }
        // Read once, here ([`slow_extras`]); none with it unset.
        let extras =
            if running { slow_extras(workers, std::thread::available_parallelism().map_or(2, |n| n.get())) } else { 0 };
        for i in 0..extras {
            let spawned = std::thread::Builder::new()
                .name(format!("victory-pipelines-slow-{i}"))
                .stack_size(stack_bytes())
                .spawn(|| {
                    let lowest = std::env::var_os("VICTORY_PIPELINE_LOWEST").is_none_or(|v| v != "0");
                    // SAFETY: a plain call on our own thread.
                    unsafe {
                        use windows::Win32::System::Threading::*;
                        let priority = if lowest { THREAD_PRIORITY_LOWEST } else { THREAD_PRIORITY_BELOW_NORMAL };
                        let _ = SetThreadPriority(GetCurrentThread(), priority);
                    }
                    loop {
                        let p = next_slow();
                        p.make();
                        // As the workers do: "(N being made)" comes back to
                        // zero and the cache is saved.
                        if WAITING.fetch_sub(1, Ordering::Relaxed) == 1 {
                            drained();
                        } else {
                            super::library::save(false);
                        }
                    }
                });
            match spawned {
                Ok(_) => {
                    EXTRAS.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => tracing::warn!(error = %e, "no extra pipeline thread for slow ones"),
            }
        }
        if extras > 0 {
            tracing::info!(
                extras = EXTRAS.load(Ordering::Relaxed),
                "threads that make slow pipelines while nothing is requested (VICTORY_PIPELINE_SLOW_WORKERS)"
            );
        }
        running
    })
}

/// Workers that take any pipeline (the rest, up to [`SCREEN_WORKERS`] more,
/// take passes over the screen alone).
static WORKERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Starts worker `i` (its slot in [`NOW_MAKING`]); whether it started.
fn spawn_worker(i: usize) -> bool {
    {
        {
            let screens_only = i >= WORKERS.load(Ordering::Relaxed);
            let spawned = std::thread::Builder::new()
                .name(format!("victory-pipelines-{i}"))
                .stack_size(stack_bytes())
                .spawn(move || {
                    // Below the title's own threads (loading, recording),
                    // and the streaming one, which is below normal itself
                    // (`VICTORY_PIPELINE_LOWEST=0`: level with it, as before).
                    let lowest = !screens_only && std::env::var_os("VICTORY_PIPELINE_LOWEST").is_none_or(|v| v != "0");
                    // SAFETY: a plain call on our own thread.
                    unsafe {
                        use windows::Win32::System::Threading::*;
                        let priority = if lowest { THREAD_PRIORITY_LOWEST } else { THREAD_PRIORITY_BELOW_NORMAL };
                        let _ = SetThreadPriority(GetCurrentThread(), priority);
                    }
                    let demand = lowest && demand_normal();
                    let mut at_normal = false;
                    loop {
                        let p = next(screens_only);
                        if demand {
                            let demanded = p.used.load(Ordering::Relaxed) || p.scene_input;
                            if demanded != at_normal {
                                // SAFETY: a plain call on our own thread.
                                unsafe {
                                    use windows::Win32::System::Threading::*;
                                    let priority = if demanded { THREAD_PRIORITY_NORMAL } else { THREAD_PRIORITY_LOWEST };
                                    let _ = SetThreadPriority(GetCurrentThread(), priority);
                                }
                                at_normal = demanded;
                            }
                        }
                        // SAFETY: a plain query of this thread.
                        let tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
                        *NOW_MAKING[i.min(NOW_MAKING.len() - 1)].lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(Making { pipeline: p.clone(), thread: tid, since: Instant::now() });
                        let began = Instant::now();
                        p.make();
                        *NOW_MAKING[i.min(NOW_MAKING.len() - 1)].lock().unwrap_or_else(|e| e.into_inner()) = None;
                        let (slow, big) = (p.was_slow.load(Ordering::Relaxed), p.was_big.load(Ordering::Relaxed));
                        if slow || big {
                            let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
                            if slow {
                                queue.slow_now -= 1;
                            }
                            if big {
                                queue.big_now = queue.big_now.saturating_sub(1);
                            }
                            AVAILABLE.notify_all();
                        }
                        if big {
                            tracing::info!(
                                shaders = ?p.shaders,
                                ms = began.elapsed().as_millis() as u64,
                                "big host pipeline made (VICTORY_PIPELINE_SMALL_FIRST)"
                            );
                        }
                        if WAITING.fetch_sub(1, Ordering::Relaxed) == 1 {
                            drained();
                        } else {
                            super::library::save(false);
                        }
                    }
                });
            match spawned {
                Err(e) => {
                    tracing::warn!(error = %e, "no pipeline worker");
                    false
                }
                Ok(_) => true,
            }
        }
    }
}

/// What a worker is making, on which thread, since when.
struct Making {
    pipeline: Arc<Pending>,
    thread: u32,
    since: Instant,
}

/// What each worker is making ([`stalled`], [`reap`]).
static NOW_MAKING: [Mutex<Option<Making>>; 80] = [const { Mutex::new(None) }; 80];

/// Whether the thread with id `tid` has ended (or is no more).
fn ended(tid: u32) -> bool {
    use windows::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows::Win32::System::Threading::{GetExitCodeThread, OpenThread, THREAD_QUERY_LIMITED_INFORMATION};
    // SAFETY: plain queries of a thread of this process, its handle closed.
    unsafe {
        let Ok(thread) = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, false, tid) else {
            return true;
        };
        let mut code = 0u32;
        let ok = GetExitCodeThread(thread, &mut code).is_ok();
        let _ = CloseHandle(thread);
        ok && code != STILL_ACTIVE.0 as u32
    }
}

/// The names the title's shader containers carry (`CS_..._1234abcd`), for
/// the log: printable runs of a stage prefix, an underscore and more.
fn names(p: &Pending) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for shader in &p.shaders {
        for name in super::container_names(&shader.container) {
            if !found.contains(&name) {
                found.push(name);
            }
        }
    }
    found
}

/// Pipelines whose worker ended while making them (a stack overflow in the
/// host's compiler ends a thread under Wine without an exception anyone can
/// catch): made once more on a thread with [`RESCUE_STACK`] ([`rescue`]), and the
/// worker started again. A pipeline whose second making ends its thread too is
/// failed, so draws go without it at once and no frame waits for it, and noted,
/// so no later run makes it. Before this, the pipeline stayed "being made" for
/// good, and every frame that drew with it waited the whole half second (run 6:
/// 500 ms of each 525 ms frame); then it was failed at the first death, and its
/// dispatch dropped (#39: `CS_Prop_BatchNoCull` under Proton, right before the
/// title's write to 0 at +0x23cf683).
fn reap() {
    for (i, slot) in NOW_MAKING.iter().enumerate() {
        let dead = {
            let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
            match slot.as_ref() {
                Some(m) if m.since.elapsed() > Duration::from_secs(2) && ended(m.thread) => slot.take(),
                _ => None,
            }
        };
        let Some(m) = dead else { continue };
        let p = &m.pipeline;
        let (slow, big) = (p.was_slow.load(Ordering::Relaxed), p.was_big.load(Ordering::Relaxed));
        if slow || big {
            let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            if slow {
                queue.slow_now = queue.slow_now.saturating_sub(1);
            }
            if big {
                queue.big_now = queue.big_now.saturating_sub(1);
            }
            AVAILABLE.notify_all();
        }
        let _ = WAITING.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |w| Some(w.saturating_sub(1)));
        let again = rescues() && !p.rescued.swap(true, Ordering::AcqRel) && rescue(p.clone());
        tracing::warn!(
            pipeline = %hashes(p),
            names = ?names(p),
            key = %p.key,
            thread = m.thread,
            after_ms = m.since.elapsed().as_millis() as u64,
            again,
            "a pipeline worker ended while making a pipeline (a stack overflow in the host's compiler?): \
             made again on a thread with a larger stack if `again` (VICTORY_PIPELINE_RESCUE=0: not), \
             and the worker is started again"
        );
        if !again {
            give_up(p);
        }
        spawn_worker(i);
    }
    let gone: Vec<Making> = {
        let mut rescuing = RESCUING.lock().unwrap_or_else(|e| e.into_inner());
        let (gone, alive) = std::mem::take(&mut *rescuing).into_iter().partition(|m| m.pipeline.made.get().is_some() || ended(m.thread));
        *rescuing = alive;
        gone
    };
    for m in gone {
        if m.pipeline.made.get().is_none() {
            tracing::warn!(
                pipeline = %hashes(&m.pipeline),
                names = ?names(&m.pipeline),
                key = %m.pipeline.key,
                after_ms = m.since.elapsed().as_millis() as u64,
                "making a pipeline ended its thread again, with a stack of 4 GiB: \
                 its draws and dispatches go without it, later runs leave it out (VICTORY_REFUSED_RETRY=1: tried again)"
            );
            give_up(&m.pipeline);
        }
    }
}

/// The stack of the thread that makes a pipeline again after its worker ended ([`rescue`]):
/// reserved only, its pages committed as they are used. vkd3d-proton converts DXIL
/// recursively over its control flow, and one compute program used all 256 MiB of
/// a worker's ([`victory_shader::emit::PIPELINE_STACK`]).
const RESCUE_STACK: usize = 4 << 30;

/// Pipelines being made again on a thread of their own ([`rescue`]), for [`reap`].
static RESCUING: Mutex<Vec<Making>> = Mutex::new(Vec::new());

/// Whether a pipeline whose worker ended is made again ([`rescue`]); `VICTORY_PIPELINE_RESCUE=0`: not.
fn rescues() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PIPELINE_RESCUE").is_none_or(|v| v != "0"))
}

/// Makes `p` again on a thread with [`RESCUE_STACK`]; whether that thread started.
fn rescue(p: Arc<Pending>) -> bool {
    rescue_with(p, |p| HostPipeline::new(&p.shaders, p.graphics.as_deref()))
}

fn rescue_with(p: Arc<Pending>, build: impl FnOnce(&Pending) -> Option<HostPipeline> + Send + 'static) -> bool {
    let (tell, told) = std::sync::mpsc::channel();
    let pipeline = p.clone();
    let started = std::thread::Builder::new()
        .name("victory-pipeline-rescue".to_owned())
        .stack_size(RESCUE_STACK)
        .spawn(move || {
            // SAFETY: a plain query of this thread.
            let _ = tell.send(unsafe { windows::Win32::System::Threading::GetCurrentThreadId() });
            let made = catch_unwind(AssertUnwindSafe(|| build(&pipeline))).unwrap_or(None);
            let _ = pipeline.made.set(made);
            let (lock, done) = &DONE;
            let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
            done.notify_all();
        });
    if started.is_err() {
        return false;
    }
    let Ok(thread) = told.recv() else { return false };
    RESCUING.lock().unwrap_or_else(|e| e.into_inner()).push(Making { pipeline: p, thread, since: Instant::now() });
    true
}

/// `p` is not made: its draws and dispatches go without it, no one waits for it, and no
/// later run makes it.
fn give_up(p: &Pending) {
    p.failed.store(true, Ordering::Release);
    super::library::note_refused(&p.key, &hashes(p));
    let (lock, done) = &DONE;
    let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
    done.notify_all();
}

/// A wait used up what was left of the frame's budget and `p` is still not
/// made: said, at most every 2 s, with what the workers are making, so a
/// pipeline that nobody makes (or whose making does not end) is named.
fn stalled(p: &Pending, waited: Duration) {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
            return;
        }
        *last = Some(Instant::now());
    }
    let workers: Vec<String> = NOW_MAKING
        .iter()
        .enumerate()
        .filter_map(|(i, w)| {
            let w = w.lock().unwrap_or_else(|e| e.into_inner());
            w.as_ref().map(|m| {
                format!("{i}: {} on thread {} for {} ms", hashes(&m.pipeline), m.thread, m.since.elapsed().as_millis())
            })
        })
        .collect();
    let queued = {
        let q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        format!(
            "screen {}, requested {}, early {}, slow {} ({} of them being made)",
            q.screen.len(),
            q.requested.len(),
            q.early.len(),
            q.slow.len(),
            q.slow_now
        )
    };
    tracing::warn!(
        pipeline = %hashes(p),
        key = %p.key,
        screen = p.screen,
        queue_state = p.queue_state.load(Ordering::Relaxed),
        waited_ms = waited.as_millis() as u64,
        waiting = WAITING.load(Ordering::Relaxed),
        %queued,
        making = ?workers,
        "a pipeline waited for the whole of the frame's budget and is not made"
    );
}

/// The most pipelines waiting at once since the workers last ran out.
static PEAK: AtomicU64 = AtomicU64::new(0);

/// The workers ran out of work: logged after a batch of 10 or more, and
/// the cache saved (at most every 20 s).
fn drained() {
    use super::library::{EARLY, LOADED, MADE};
    if PEAK.swap(0, Ordering::Relaxed) >= 10 {
        tracing::info!(
            made = MADE.load(Ordering::Relaxed),
            loaded = LOADED.load(Ordering::Relaxed),
            started_early = EARLY.load(Ordering::Relaxed),
            slow_this_run = super::library::SLOW_NOW.load(Ordering::Relaxed),
            "host pipelines all made"
        );
    }
    super::library::save(false);
}

/// Diagnostic, menu only (`VICTORY_PSO_DROP_TEST=1`): 25 s after the first
/// pipeline, the host pipelines made but never requested by a draw or
/// dispatch get one extra release, so the driver destroys them (their
/// handles then dangle: never enter the world with this on). Whether the
/// card memory the driver keeps per pipeline (nvidia-smi) comes back. Only
/// in builds with diagnostics, as it leaves dangling handles on purpose.
fn drop_test(p: &Arc<Pending>) {
    if !cfg!(feature = "diagnostics") {
        return;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    static ALL: Mutex<Vec<std::sync::Weak<Pending>>> = Mutex::new(Vec::new());
    static STARTED: std::sync::Once = std::sync::Once::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_PSO_DROP_TEST").is_some_and(|v| v == "1")) {
        return;
    }
    ALL.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::downgrade(p));
    STARTED.call_once(|| {
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(25));
            let all = ALL.lock().unwrap_or_else(|e| e.into_inner());
            let (mut made, mut dropped) = (0, 0);
            for p in all.iter().filter_map(std::sync::Weak::upgrade) {
                let Some(Some(host)) = p.made.get() else { continue };
                made += 1;
                if p.used.load(Ordering::Relaxed) {
                    continue;
                }
                use windows::core::Interface;
                // SAFETY: diagnostic; drops the one reference the host pipeline holds.
                drop(unsafe { windows::Win32::Graphics::Direct3D12::ID3D12PipelineState::from_raw(host.pso.as_raw()) });
                dropped += 1;
            }
            tracing::warn!(made, dropped, "PSO DROP TEST: unused host pipelines released");
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialization_producers_are_started_early_without_classifying_recurring_skinning() {
        let pending = |stage: &'static str, text: &[u8]| {
            // Real containers identify their stage. Keep the synthetic
            // containers distinct too: the shader factory deduplicates bytes.
            let data = [stage.as_bytes(), b":", text].concat();
            Pending::new(vec![super::super::shader(stage, &data)], None)
        };
        let name = b"CS_ComputeBlendshapeMappings";
        let p = pending("compute", name);
        assert!(p.required_initialization && p.scene_input && p.screen);
        assert!(!pending("pixel", name).required_initialization);
        assert!(!pending("compute", b"CS_PedStandardSkinning_0").required_initialization);
    }

    #[cfg(feature = "diagnostics")]
    #[test]
    fn an_intentionally_skipped_pipeline_reports_its_reason() {
        let mut pending = Pending::new(Vec::new(), None);
        assert_eq!(missing(&pending).as_deref(), Some("being made"));
        pending.left_out = Some("sample pass disabled");
        let pending = Arc::new(pending);
        assert!(ready(&pending).is_none());
        assert_eq!(pending.queue_state.load(Ordering::Relaxed), NOT_QUEUED);
        assert_eq!(missing(&pending).as_deref(), pending.left_out);
    }

    #[test]
    fn first_initialization_dispatch_waits_for_the_compiler_past_the_frame_budget() {
        let mut p = Pending::new(Vec::new(), None);
        p.required_initialization = true;
        // A worker has already claimed this pipeline, but its driver compile
        // has not finished. No real GPU or proprietary shader is needed.
        p.queue_state.store(MAKING, Ordering::Relaxed);
        let p = Arc::new(p);
        let entered = std::sync::Barrier::new(2);
        let (release, gate) = std::sync::mpsc::channel();
        let (returned, result) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let worker = p.clone();
            let worker_entered = &entered;
            scope.spawn(move || {
                worker.make_with(|| {
                    worker_entered.wait();
                    gate.recv().unwrap();
                    None
                });
            });
            entered.wait();
            scope.spawn(|| returned.send(ready(&p).is_some()).unwrap());
            // The default frame budget is 500 ms. The dispatch must still
            // be waiting after that budget, rather than returning pending.
            let early = result.recv_timeout(Duration::from_millis(650));
            release.send(()).unwrap();
            assert!(matches!(early, Err(std::sync::mpsc::RecvTimeoutError::Timeout)));
            assert!(!result.recv_timeout(Duration::from_secs(10)).unwrap());
        });
        assert!(p.made.get().is_some());
        assert!(!p.reported_pending.load(Ordering::Relaxed));
    }

    #[test]
    fn worker_count_follows_the_processors_and_the_switch() {
        assert_eq!(worker_count(None, 1), 2);
        assert_eq!(worker_count(None, 24), 16);
        assert_eq!(worker_count(None, 64), 16);
        assert_eq!(worker_count(Some(0), 24), 1);
        assert_eq!(worker_count(Some(20), 24), 20);
        assert_eq!(worker_count_for(None, 8, true), 6);
        assert_eq!(worker_count_for(None, 16, true), 8);
        assert_eq!(worker_count_for(None, 24, true), 8);
        assert_eq!(worker_count_for(Some(12), 8, true), 12);
    }

    /// A thread that ends while making a pipeline without unwinding (ExitThread: what a
    /// stack overflow in vkd3d-proton does under Wine) leaves it "being made". A second
    /// caller waits instead of making it too or waiting for ever; [`rescue_with`] makes it
    /// and wakes it, and a rescue that ends its thread too has [`reap`] give it up.
    #[test]
    fn a_pipeline_whose_maker_ended_is_made_again_or_given_up() {
        fn ends_its_thread(p: Arc<Pending>) {
            std::thread::spawn(move || {
                p.make_with(|| {
                    // SAFETY: ends this test thread, which holds nothing but `p`'s claim.
                    unsafe { windows::Win32::System::Threading::ExitThread(0) }
                })
            });
        }
        let waits_for = |p: &Arc<Pending>| {
            let (tell, told) = std::sync::mpsc::channel();
            let q = p.clone();
            std::thread::spawn(move || {
                q.make_with(|| panic!("the second caller must not make it too"));
                let _ = tell.send(q.made.get().is_some());
            });
            told
        };
        for rescue_ends_too in [false, true] {
            let mut p = Pending::new(Vec::new(), None);
            p.key = format!("rescue-test-{rescue_ends_too}");
            let p = Arc::new(p);
            ends_its_thread(p.clone());
            let started = Instant::now();
            while !p.building.load(Ordering::Acquire) && started.elapsed() < Duration::from_secs(10) {
                std::thread::yield_now();
            }
            let told = waits_for(&p);
            assert!(told.recv_timeout(Duration::from_millis(300)).is_err(), "the second caller waits");
            assert!(rescue_with(p.clone(), move |_| {
                if rescue_ends_too {
                    // SAFETY: as above, the rescue thread.
                    unsafe { windows::Win32::System::Threading::ExitThread(0) }
                }
                None
            }));
            if rescue_ends_too {
                let started = Instant::now();
                while !p.failed.load(Ordering::Acquire) && started.elapsed() < Duration::from_secs(10) {
                    reap();
                    std::thread::sleep(Duration::from_millis(20));
                }
                assert!(p.failed.load(Ordering::Acquire), "given up once the rescue ended too");
                assert_eq!(told.recv_timeout(Duration::from_secs(10)), Ok(false));
            } else {
                assert_eq!(told.recv_timeout(Duration::from_secs(10)), Ok(true), "made by the rescue");
                assert!(!p.failed.load(Ordering::Acquire));
            }
        }
    }

    /// A panic inside a build must not take the worker thread with it, nor
    /// leave the queue entry open for ever (tnv 4f5ae578).
    #[test]
    fn a_panicking_pipeline_is_refused_and_the_worker_continues() {
        let bad = Arc::new(Pending::new(Vec::new(), None));
        let good = Arc::new(Pending::new(Vec::new(), None));
        let failed = bad.clone();
        let next = good.clone();
        let worker = std::thread::spawn(move || {
            failed.make_with(|| panic!("synthetic pipeline build panic"));
            next.make_with(|| None);
        });

        worker.join().expect("the pipeline worker should survive");
        assert!(matches!(bad.made.get(), Some(None)));
        assert!(matches!(good.made.get(), Some(None)));

        bad.make_with(|| panic!("the refused pipeline should stay complete"));
        assert!(matches!(bad.made.get(), Some(None)));
    }

    #[test]
    fn worker_stack_follows_the_switch() {
        assert_eq!(stack_mb(None), None);
        assert_eq!(stack_mb(Some(64)), Some(64));
        assert_eq!(stack_mb(Some(0)), Some(2));
        assert_eq!(stack_mb(Some(100_000)), Some(4096));
    }

    /// A first use queues the pipeline and, within the budget, gets the
    /// worker's answer (here: no host pipeline for no shaders).
    #[test]
    fn first_use_is_made_by_a_worker() {
        let p = Arc::new(Pending::new(Vec::new(), None));
        assert!(ready(&p).is_none());
        assert_ne!(p.queue_state.load(Ordering::Relaxed), NOT_QUEUED);
        let started = Instant::now();
        while p.made.get().is_none() && started.elapsed() < Duration::from_secs(10) {
            std::thread::yield_now();
        }
        assert!(matches!(p.made.get(), Some(None)));
    }

    #[test]
    fn pending_pipeline_is_recorded_for_the_next_launch() {
        let mut p = Pending::new(Vec::new(), None);
        p.key = "pending-pipeline-test".to_owned();
        // Simulate a worker that has taken the job but cannot finish it yet.
        p.queue_state.store(MAKING, Ordering::Relaxed);
        let p = Arc::new(p);

        assert!(!super::super::library::wanted_early(&p.key));
        // A compute pipeline is made at once when dispatches wait for theirs
        // (#1312, the default; it has no shaders here, so nothing comes of
        // it); either way it is noted for the next launch.
        assert!(ready(&p).is_none());
        assert!(super::super::library::wanted_early(&p.key));
    }

    #[test]
    fn draws_promote_early_pipelines_without_claiming_them_twice() {
        let earlier = Arc::new(Pending::new(Vec::new(), None));
        let promoted = Arc::new(Pending::new(Vec::new(), None));
        let requested = Arc::new(Pending::new(Vec::new(), None));
        let mut queue = Queue::new();

        assert_eq!(queue.push(&earlier, EARLY), Some(true));
        assert_eq!(queue.push(&promoted, EARLY), Some(true));
        assert_eq!(queue.push(&requested, REQUESTED), Some(true));
        assert_eq!(queue.push(&promoted, REQUESTED), Some(false));
        assert_eq!(queue.push(&promoted, REQUESTED), None);

        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &requested));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &promoted));
        assert_eq!(queue.push(&promoted, REQUESTED), None);
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &earlier));
        assert!(queue.pop(false, 1).is_none());
    }

    #[test]
    fn pipelines_known_to_take_long_leave_workers_for_the_others() {
        let new = || Arc::new(Pending::new(Vec::new(), None));
        let (long, longer, asked, quick) = (new(), new(), new(), new());
        let mut queue = Queue::new();
        for p in [&long, &longer, &asked] {
            assert_eq!(queue.push_as(p, EARLY, true), Some(true));
        }
        assert_eq!(queue.push_as(&quick, EARLY, false), Some(true));
        // The quick one first, then one long one at a time; one a draw asks
        // for waits for nobody.
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &quick));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &long));
        assert!(queue.pop(false, 1).is_none());
        assert_eq!(queue.push_as(&asked, REQUESTED, true), Some(false));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &asked));
        assert!(!asked.was_slow.load(Ordering::Relaxed));
        assert!(queue.pop(false, 1).is_none());
        queue.slow_now -= 1;
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &longer));
        assert!(queue.pop(false, 1).is_none());
    }

    /// A compute pipeline of a container of `kb` KB.
    fn compute(kb: usize, fill: u8) -> Arc<Pending> {
        Arc::new(Pending::new(vec![super::super::shader("compute", &vec![fill; kb << 10])], None))
    }

    #[test]
    fn big_compute_programs_are_told_apart_by_size() {
        assert!(compute(64, 1).big);
        assert!(compute(16, 2).big);
        assert!(!compute(15, 3).big);
        assert!(!Arc::new(Pending::new(Vec::new(), None)).big);
    }

    /// With the split, requested small ones come before requested big ones,
    /// those before early ones, and no more big ones than the cap are made
    /// at once; without it, the order is the queue's.
    #[test]
    fn small_ones_go_first_and_big_ones_stay_within_the_cap() {
        let (big_a, big_c) = (compute(64, 4), compute(32, 5));
        let small_b = compute(1, 6);
        let small_early = compute(2, 7);
        let big_early = compute(20, 8);
        let mut queue = Queue::new();
        assert_eq!(queue.push_with(&big_a, REQUESTED, false, true), Some(true));
        assert_eq!(queue.push_with(&small_b, REQUESTED, false, true), Some(true));
        assert_eq!(queue.push_with(&big_c, REQUESTED, false, true), Some(true));
        assert_eq!(queue.push_with(&small_early, EARLY, false, true), Some(true));
        assert_eq!(queue.push_with(&big_early, EARLY, false, true), Some(true));

        let cap = Some(1);
        assert!(Arc::ptr_eq(&queue.pop_with(false, 1, cap).unwrap(), &small_b), "the requested small one first");
        assert!(Arc::ptr_eq(&queue.pop_with(false, 1, cap).unwrap(), &big_a), "then a requested big one");
        assert!(big_a.was_big.load(Ordering::Relaxed));
        assert!(Arc::ptr_eq(&queue.pop_with(false, 1, cap).unwrap(), &small_early), "the cap is reached: an early small one");
        assert!(queue.pop_with(false, 1, cap).is_none(), "only big ones left, and one is being made");
        queue.big_now -= 1;
        assert!(Arc::ptr_eq(&queue.pop_with(false, 1, cap).unwrap(), &big_c), "room again: the next requested big one");
        queue.big_now -= 1;
        assert!(Arc::ptr_eq(&queue.pop_with(false, 1, cap).unwrap(), &big_early));
        assert!(queue.pop_with(false, 1, cap).is_none());

        // Promoted from early to requested, a big one is taken once.
        let promoted = compute(48, 9);
        assert_eq!(queue.push_with(&promoted, EARLY, false, true), Some(true));
        assert_eq!(queue.push_with(&promoted, REQUESTED, false, true), Some(false));
        queue.big_now -= 1;
        assert!(Arc::ptr_eq(&queue.pop_with(false, 1, cap).unwrap(), &promoted));
        queue.big_now -= 1;
        assert!(queue.pop_with(false, 1, cap).is_none(), "its stale early entry is skipped");

        // A slow one that is big waits for room among the big ones too.
        let (slow_big, slow_small) = (compute(40, 12), compute(3, 13));
        queue.push_with(&slow_big, EARLY, true, true);
        queue.push_with(&slow_small, EARLY, true, true);
        queue.big_now = 1;
        assert!(Arc::ptr_eq(&queue.pop_with(false, 4, cap).unwrap(), &slow_small));
        assert!(queue.pop_with(false, 4, cap).is_none());
        queue.big_now = 0;
        assert!(Arc::ptr_eq(&queue.pop_with(false, 4, cap).unwrap(), &slow_big));

        // Without the split: as queued.
        let (x, y) = (compute(64, 10), compute(1, 11));
        let mut queue = Queue::new();
        queue.push_with(&x, REQUESTED, false, false);
        queue.push_with(&y, REQUESTED, false, false);
        assert!(Arc::ptr_eq(&queue.pop_with(false, 1, None).unwrap(), &x));
        assert!(!x.was_big.load(Ordering::Relaxed));
    }

    /// A wait is given up before it begins only when it cannot end within
    /// the budget: the pipeline was first asked for longer ago than that, or
    /// no worker has it and the front of the line has stood that long.
    #[test]
    fn a_wait_that_cannot_end_in_the_budget_is_not_begun() {
        let budget = Duration::from_millis(500);
        let (young, old) = (Some(Duration::from_millis(20)), Some(Duration::from_millis(501)));
        assert_eq!(skip_wait(false, young, Some(Duration::ZERO), budget), None);
        assert_eq!(skip_wait(false, None, None, budget), None);
        assert_eq!(skip_wait(true, old, young, budget), None);
        assert_eq!(skip_wait(true, old, Some(budget), budget), None);
        assert_eq!(skip_wait(true, young, old, budget), Some(Skip::Old));
        assert_eq!(skip_wait(false, None, old, budget), Some(Skip::Old));
        assert_eq!(skip_wait(false, old, Some(Duration::ZERO), budget), Some(Skip::Behind));
        assert_eq!(skip_wait(false, old, None, budget), Some(Skip::Behind));
        assert_eq!(since(0, 10_000), None);
        assert_eq!(since(1, 601), Some(Duration::from_millis(600)));
        assert_eq!(since(700, 601), Some(Duration::ZERO));
    }

    /// The front of each requested line is its oldest entry no worker took.
    #[test]
    fn the_front_of_the_line_is_the_oldest_requested_one() {
        let new = || Arc::new(Pending::new(Vec::new(), None));
        let (early, first, second) = (new(), new(), new());
        let mut queue = Queue::new();
        assert_eq!(queue.front_ms(), [0, 0]);
        assert_eq!(queue.push_as(&early, EARLY, false), Some(true));
        assert_eq!(queue.front_ms(), [0, 0]);
        assert_eq!(queue.push_as(&first, REQUESTED, false), Some(true));
        first.queued_ms.store(7, Ordering::Relaxed);
        assert_eq!(queue.push_as(&second, REQUESTED, false), Some(true));
        second.queued_ms.store(9, Ordering::Relaxed);
        assert_eq!(queue.front_ms(), [7, 0]);
        assert!(Arc::ptr_eq(&queue.pop_with(false, 1, None).unwrap(), &first));
        assert_eq!(queue.front_ms(), [9, 0]);
        assert!(Arc::ptr_eq(&queue.pop_with(false, 1, None).unwrap(), &second));
        assert_eq!(queue.front_ms(), [0, 0]);
        assert_eq!(early.queued_ms.load(Ordering::Relaxed), 0);
    }

    /// An extra thread takes a slow pipeline only while nothing is requested,
    /// skips one promoted since, and leaves the workers' slow count alone; the
    /// extras are capped at the processors left.
    #[test]
    fn extra_threads_take_slow_ones_only_when_nothing_is_asked_for() {
        let new = || Arc::new(Pending::new(Vec::new(), None));
        let (long, promoted, longer, asked) = (new(), new(), new(), new());
        let mut queue = Queue::new();
        for p in [&long, &promoted, &longer] {
            assert_eq!(queue.push_as(p, EARLY, true), Some(true));
        }
        assert_eq!(queue.push_as(&asked, REQUESTED, false), Some(true));
        assert!(queue.take_slow().is_none());
        assert!(Arc::ptr_eq(&queue.pop_with(false, 0, None).unwrap(), &asked));
        assert!(Arc::ptr_eq(&queue.take_slow().unwrap(), &long));
        assert_eq!(long.queue_state.load(Ordering::Relaxed), MAKING);
        assert!(!long.was_slow.load(Ordering::Relaxed));
        assert_eq!(queue.slow_now, 0);
        assert_eq!(queue.push_as(&promoted, REQUESTED, true), Some(false));
        assert!(Arc::ptr_eq(&queue.pop_with(false, 0, None).unwrap(), &promoted));
        assert!(Arc::ptr_eq(&queue.take_slow().unwrap(), &longer));
        assert!(queue.take_slow().is_none());
        assert_eq!(extras_for(12, 16, 32), 12);
        assert_eq!(extras_for(20, 16, 32), 12);
        assert_eq!(extras_for(4, 16, 8), 0);
        assert_eq!(extras_for(0, 2, 32), 0);
    }

    /// A pipeline still being made waits the full budget in the first frame
    /// that waits for it, and `VICTORY_PIPELINE_WAIT_AGAIN_MS` in later ones.
    #[test]
    fn later_frames_wait_the_again_budget() {
        let full = Duration::from_millis(500);
        let again = Some(Duration::from_millis(8));
        assert_eq!(budget_for(0, 7, full, again), full);
        assert_eq!(budget_for(8, 7, full, again), full);
        assert_eq!(budget_for(8, 9, full, again), Duration::from_millis(8));
        assert_eq!(budget_for(8, 9, full, None), full);
    }

    /// Passes over the screen go before all others, and workers of their own
    /// take nothing else.
    #[test]
    fn passes_over_the_screen_go_first() {
        let of = |screen| {
            let mut p = Pending::new(Vec::new(), None);
            p.screen = screen;
            Arc::new(p)
        };
        let (world, screen) = (of(false), of(true));
        let mut queue = Queue::new();
        assert_eq!(queue.push(&world, REQUESTED), Some(true));
        assert_eq!(queue.push(&screen, REQUESTED), Some(true));
        assert!(Arc::ptr_eq(&queue.pop(true, 1).unwrap(), &screen));
        assert!(queue.pop(true, 1).is_none());
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &world));
    }
}
