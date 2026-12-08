//! `AC-052` / `AC-053`: the steady-silence cascade paths (Stage-0 resampler
//! bypass + Stage-1 withhold) must perform **zero heap allocations**.
//!
//! This is a dedicated integration-test binary so the counting global
//! allocator observes a single-threaded, isolated process.

use mimir_audio::{EnergySpectralVad, SpeechSegmentPipeline, StreamingResampler};
use mimir_core::config::AudioConfig;
use mimir_core::{EventBus, MimirStore};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static FIRST_SIZE: AtomicUsize = AtomicUsize::new(0);
static FIRST_ALIGN: AtomicUsize = AtomicUsize::new(0);

struct CountingAlloc;

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.load(Ordering::SeqCst) && ALLOCS.fetch_add(1, Ordering::SeqCst) == 0 {
            FIRST_SIZE.store(layout.size(), Ordering::SeqCst);
            FIRST_ALIGN.store(layout.align(), Ordering::SeqCst);
        }
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if COUNTING.load(Ordering::SeqCst) && ALLOCS.fetch_add(1, Ordering::SeqCst) == 0 {
            FIRST_SIZE.store(new_size, Ordering::SeqCst);
            FIRST_ALIGN.store(layout.align(), Ordering::SeqCst);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn lcg_noise(seed: u32, n: usize, amp: f32) -> Vec<f32> {
    let mut rng = seed;
    (0..n)
        .map(|_| {
            rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((rng >> 16) as f32 / 65_536.0 - 0.5) * amp
        })
        .collect()
}

#[test]
fn steady_silence_is_allocation_free_ac052_ac053() {
    // ---- Stage-0: resampler bypass over ~60 s of gated room silence ----
    let mut res = StreamingResampler::new(48_000).unwrap();
    let noise = lcg_noise(5, 1024, 0.002);
    let mut out = Vec::with_capacity(4096);
    res.process_into(&noise, &mut out).unwrap(); // warm up the ring
    ALLOCS.store(0, Ordering::SeqCst);
    COUNTING.store(true, Ordering::SeqCst);
    for _ in 0..2_800 {
        res.process_into(&noise, &mut out).unwrap();
    }
    COUNTING.store(false, Ordering::SeqCst);
    assert_eq!(
        ALLOCS.load(Ordering::SeqCst),
        0,
        "Stage-0 steady silence allocates (first: size={} align={})",
        FIRST_SIZE.load(Ordering::SeqCst),
        FIRST_ALIGN.load(Ordering::SeqCst)
    );
    assert!(out.is_empty());
    let t = res.stage0_telemetry();
    assert_eq!(t.gated_chunks, 2_801);
    assert!(t.ring_dropped_samples > 0);

    // ---- Stage-1: pipeline withhold path over ~64 s of room silence ----
    let bus = EventBus::default();
    let store = MimirStore::open_in_memory().unwrap();
    let mut pipe = SpeechSegmentPipeline::new(
        AudioConfig::default(),
        None,
        Box::new(EnergySpectralVad::default()),
        store,
        bus,
    );
    let frame = lcg_noise(6, 512, 0.002);
    pipe.push_samples(&frame, 1_000).unwrap(); // warm up the backlog
    ALLOCS.store(0, Ordering::SeqCst);
    COUNTING.store(true, Ordering::SeqCst);
    let mut now = 1_032i64;
    for _ in 0..2_000 {
        pipe.push_samples(&frame, now).unwrap();
        now += 32;
    }
    COUNTING.store(false, Ordering::SeqCst);
    assert_eq!(ALLOCS.load(Ordering::SeqCst), 0, "Stage-1 steady silence allocates");
    let t = pipe.stage1_telemetry();
    assert_eq!(t.wakeups, 0);
    assert!(t.backlog_dropped_frames > 0);
    assert!(!pipe.is_stage1_awake());
}
