//! Diagnostics: the pass recorder. For chosen
//! programs (`LARP_RECORD`), everything an execution reads and writes, on
//! the card: its textures copied before and after it, its tables' constants
//! as the title had them at the bind and at the submission and as the card
//! reads them, and where it stands among the run's submissions. The title's
//! clears are lines among them ([`clear`]).
//!
//! Two ways to keep it:
//! - The ring: the copies go into one buffer on the card, the records of the
//!   last [`RING_FRAMES`] frames are kept, and nothing is read back
//!   until a trigger fires (a flash in the presented picture,
//!   `LARP_RECORD_FLASH=1`). Then the ring is read back and saved as
//!   `record-<frame>-<n>/`.
//! - The toggle (F8): every
//!   frame's copies go straight into read-back buffers of a pool, and a
//!   writer thread saves each once the card has run its list, into
//!   `record-toggle-<first frame>/`. `LARP_RECORD_AT` starts it once by
//!   itself: at a present frame (`3000`) or so many seconds after the first
//!   present (`90s`). `LARP_RECORD_FOR` stops a recording after so many
//!   frames (3 when `LARP_RECORD_AT` is set, otherwise only F8 stops it).
//!
//! A copy goes into a buffer with the texture's placed footprint (the bytes
//! a texture of the same format holds, row by row), as `PRB1` files hold
//! them. The toggle's copies are not files of their own: a read-back chunk
//! is one file and a frame's constants are one, and `packs.txt` says where
//! each name lies in them ([`write_chunks`]). Nothing here changes a texture's layout for the title: a copy takes its
//! texture from the layout the list's last use of it needs to the copy
//! source layout and back (`crate::barriers::read_first`).

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use crate::descriptor::View;
use crate::host::HostList;
use crate::object::This;
use crate::pipeline::host::HostPipeline;

/// Placed footprints start on 512 bytes.
const ALIGN: u64 = 512;
/// The read-back buffer a save of the ring goes through.
const STAGING: u64 = 64 << 20;
/// Frames after which a list's watched executions that were never
/// submitted, and a toggle chunk's copies whose lists were never submitted,
/// are given up.
const GIVE_UP: u64 = 120;

// ----------------------------------------------------------------------------
// Switches

struct Watch {
    /// 8 or 16 lowercase hex digits: the program hash's first digits.
    prefix: String,
    /// Textures too (no `:c` suffix).
    textures: bool,
}

/// Frames the ring keeps, sized to the flash detector's 4 slots (`SLOTS`): a
/// flash in frame b is found once frame b+1's rows are read, up to 3
/// presents later, so at that present the ring must still hold b-1 to b+4.
const RING_FRAMES: usize = 8;
/// The most bytes of one constant range kept.
const CONST_MAX: u32 = 4096;
/// Saves of the ring at most, and the frames between two.
const MOST_SAVES: u32 = 6;
const REARM: u64 = 120;
/// The flash detector: rows and columns of blocks sampled in the presented
/// picture (rows a multiple of 4), the jump from both neighbours that is a
/// flash where the neighbours agree within `AGREE`, and the blocks that must
/// show it.
const FLASH_ROWS: u32 = 36;
const FLASH_COLUMNS: u32 = 32;
const JUMP: f32 = 0.06;
const AGREE: f32 = 0.02;
const FLASH_BLOCKS: u32 = 1;
/// The crop applies to textures of this many texels or more a side.
const CROP_MIN: u32 = 64;

struct Config {
    watch: Vec<Watch>,
    /// Executions of a watched program recorded in full per frame.
    first: u32,
    /// Texture copies and constant ranges a frame.
    copies: u32,
    consts: u32,
    ring: u64,
    flash: bool,
    /// x, y, w, h in fractions of each texture.
    crop: Option<[f32; 4]>,
    /// Depth textures are copied too.
    depth: bool,
    pool: u64,
    chunk: u64,
    backlog: u64,
    session_cap: u64,
    /// When continuous recording starts by itself (`LARP_RECORD_AT`).
    at: Option<At>,
    /// Frames a continuous recording lasts; 0: until F8 (`LARP_RECORD_FOR`).
    for_frames: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum At {
    /// At the present of this frame.
    Frame(u64),
    /// This many seconds after the first present.
    Seconds(f32),
}

fn parse_at(v: &str) -> Option<At> {
    let v = v.trim();
    match v.strip_suffix('s') {
        Some(s) => s.trim().parse().ok().filter(|s: &f32| s.is_finite() && *s >= 0.0).map(At::Seconds),
        None => v.parse().ok().map(At::Frame),
    }
}

fn var<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

fn config() -> Option<&'static Config> {
    static CONFIG: OnceLock<Option<Config>> = OnceLock::new();
    CONFIG.get_or_init(read_config).as_ref()
}

fn read_config() -> Option<Config> {
    let list = std::env::var("LARP_RECORD").ok()?;
    let mut watch = Vec::new();
    for entry in list.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let (hash, mode) = entry.split_once(':').unwrap_or((entry, ""));
        let hash = hash.trim().trim_start_matches("0x").to_ascii_lowercase();
        let mode = mode.trim();
        if !matches!(hash.len(), 8 | 16) || !hash.bytes().all(|b| b.is_ascii_hexdigit()) || !matches!(mode, "" | "c") {
            tracing::warn!("LARP_RECORD: {entry:?} is not 8 or 16 hex digits with an optional :c; left out");
            continue;
        }
        watch.push(Watch { prefix: hash, textures: mode != "c" });
    }
    if watch.is_empty() {
        tracing::warn!("LARP_RECORD: names no program, the pass recorder is off");
        return None;
    }
    let crop = std::env::var("LARP_RECORD_CROP").ok().and_then(|v| {
        let f: Vec<f32> = v.split(',').filter_map(|x| x.trim().parse().ok()).collect();
        let ok = f.len() == 4
            && f.iter().all(|x| (0.0..=1.0).contains(x))
            && f[2] > 0.0
            && f[3] > 0.0
            && f[0] + f[2] <= 1.0 + 1e-6
            && f[1] + f[3] <= 1.0 + 1e-6;
        if !ok {
            tracing::warn!("LARP_RECORD_CROP: {v:?} is not x,y,w,h in fractions of a texture, textures are copied whole");
        }
        ok.then(|| [f[0], f[1], f[2], f[3]])
    });
    let mb = |name: &str, default: u64| var(name, default).max(1) << 20;
    let at = std::env::var("LARP_RECORD_AT").ok().and_then(|v| {
        let at = parse_at(&v);
        if at.is_none() {
            tracing::warn!("LARP_RECORD_AT: {v:?} is not a frame (3000) or seconds (90s); recording starts with F8 only");
        }
        at
    });
    let c = Config {
        for_frames: var("LARP_RECORD_FOR", if at.is_some() { 3u64 } else { 0 }),
        at,
        watch,
        first: var("LARP_RECORD_FIRST", 4u32).max(1),
        copies: var("LARP_RECORD_COPIES", 64u32),
        consts: var("LARP_RECORD_CONSTANTS", 512u32),
        ring: mb("LARP_RECORD_RING_MB", 2048),
        flash: std::env::var_os("LARP_RECORD_FLASH").is_some_and(|v| v == "1"),
        crop,
        depth: var("LARP_RECORD_DEPTH", 1u32) != 0,
        pool: mb("LARP_RECORD_POOL_MB", 1024),
        chunk: mb("LARP_RECORD_CHUNK_MB", 128),
        backlog: mb("LARP_RECORD_BACKLOG_MB", 1536),
        session_cap: var("LARP_RECORD_TOGGLE_GB", 40u64).max(1) << 30,
    };
    let watched: Vec<String> =
        c.watch.iter().map(|w| format!("{}{}", w.prefix, if w.textures { "" } else { ":c" })).collect();
    tracing::debug!(
        "pass recorder (LARP_RECORD): watching {}; the first {} executions of each a frame in full; {} frames kept, \
         ring {} MiB, at most {} texture copies and {} constant ranges ({} bytes each) a frame; flash detector {}; \
         {} saves at most, {} frames apart; toggle pool {} MiB in chunks of {} MiB, backlog {} MiB, {} GiB a session; \
         crop {}, depth textures {}; F8 starts and stops continuous recording",
        watched.join(", "),
        c.first,
        RING_FRAMES,
        c.ring >> 20,
        c.copies,
        c.consts,
        CONST_MAX,
        if c.flash {
            format!(
                "on ({} rows, {} columns, a block jumps by more than {} from both neighbours that agree within {}, {} \
                 block(s))",
                FLASH_ROWS, FLASH_COLUMNS, JUMP, AGREE, FLASH_BLOCKS
            )
        } else {
            "off".to_owned()
        },
        MOST_SAVES,
        REARM,
        c.pool >> 20,
        c.chunk >> 20,
        c.backlog >> 20,
        c.session_cap >> 30,
        c.crop.map_or_else(|| "none".to_owned(), |f| format!("{:?} (textures of {} texels or more a side)", f, CROP_MIN)),
        if c.depth { "copied whole" } else { "left out" },
    );
    Some(c)
}

/// Whether the recorder is on (`LARP_RECORD` names a program).
pub fn on() -> bool {
    config().is_some()
}

/// The watched entry a stage of `p` matches first, and whether any entry it
/// matches wants textures.
fn watched(p: &HostPipeline) -> Option<(usize, bool)> {
    let c = config()?;
    let mut found = None;
    let mut textures = false;
    for s in &p.stages {
        let hash = s.shader.hash.as_bytes();
        for (i, w) in c.watch.iter().enumerate() {
            if hash.len() >= w.prefix.len() && hash[..w.prefix.len()].eq_ignore_ascii_case(w.prefix.as_bytes()) {
                found.get_or_insert(i);
                textures |= w.textures;
            }
        }
    }
    found.map(|i| (i, textures))
}

// ----------------------------------------------------------------------------
// Counts

mod at {
    pub(super) const WATCHED: usize = 0;
    pub(super) const FULL: usize = 1;
    pub(super) const COUNTED: usize = 2;
    pub(super) const COPIES: usize = 3;
    pub(super) const COPY_BYTES: usize = 4;
    pub(super) const CAP: usize = 5;
    pub(super) const ROOM: usize = 6;
    pub(super) const FROZEN: usize = 7;
    pub(super) const STATE: usize = 8;
    pub(super) const KIND: usize = 9;
    pub(super) const DROPPED: usize = 10;
    pub(super) const SAME: usize = 11;
    pub(super) const ASSET: usize = 12;
    pub(super) const CONSTS: usize = 13;
    pub(super) const CONSTS_CAP: usize = 14;
    pub(super) const CONSTS_CUT: usize = 15;
    pub(super) const CARD: usize = 16;
    pub(super) const CARD_NONE: usize = 17;
    pub(super) const PENDING_LOST: usize = 18;
    pub(super) const ROWS: usize = 19;
    pub(super) const ROWS_BUSY: usize = 20;
    pub(super) const TOGGLE_FRAMES: usize = 21;
    pub(super) const TOGGLE_DROPPED: usize = 22;
    pub(super) const QUEUED_BYTES: usize = 23;
    pub(super) const WRITTEN_BYTES: usize = 24;
    pub(super) const LOST: usize = 25;
    pub(super) const RING_BYTES: usize = 26;
    pub(super) const N: usize = 27;
}

/// Since the last report.
static COUNTS: [AtomicU64; at::N] = [const { AtomicU64::new(0) }; at::N];
/// Since the start: flashes found, triggers that were not saved (no saves
/// left, not re-armed, the toggle on), saves written.
static TRIGGERS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
/// Bytes handed to the writer and not yet written.
static QUEUED: AtomicU64 = AtomicU64::new(0);
/// The largest flash score since the last report (f32 bits).
static BEST: AtomicU32 = AtomicU32::new(0);

fn add(i: usize, n: u64) {
    COUNTS[i].fetch_add(n, Relaxed);
}

// ----------------------------------------------------------------------------
// Records

/// Where a copy's bytes are on the card.
#[derive(Clone, Copy)]
enum Dest {
    /// At this position of the ring's stream (the byte is `pos % cap`).
    Ring { pos: u64, len: u64 },
    /// In a toggle chunk.
    Pool { chunk: usize, offset: u64 },
}

/// What came of a texture copy.
enum Outcome {
    Copied(Dest),
    /// Copied before (this frame as an input, or this session as an asset
    /// texture): the execution and the place of that copy.
    Same(u64, String),
    Refused(&'static str),
}

struct TexCopy {
    /// `in` (before the execution) or `out` (after it).
    role: &'static str,
    place: String,
    /// The title's resource and the host texture.
    resource: usize,
    host: usize,
    format: u32,
    /// The footprint's format, and the texture's size (w, h, depth or
    /// slices).
    footprint: u32,
    size: [u32; 3],
    /// The box copied, in texels: x, y, w, h.
    boxed: [u32; 4],
    pitch: u32,
    rows: u32,
    state: u32,
    outcome: Outcome,
}

impl TexCopy {
    fn tail(&self, exec: u64) -> String {
        format!("e{exec}-{}-{}.prb", self.role, file_word(&self.place))
    }

    fn header(&self) -> [u32; 5] {
        [self.boxed[2], self.boxed[3], self.footprint, self.pitch, self.rows]
    }
}

struct ConstRange {
    place: String,
    address: u64,
    /// The bytes kept, and the view's size.
    size: u32,
    view: u32,
    bind: Vec<u8>,
    submit: Option<Vec<u8>>,
    card: Result<Dest, &'static str>,
}

struct Exec {
    id: u64,
    program: String,
    what: String,
    list: u64,
    /// Its place among the list's watched executions.
    pos: u32,
    record_frame: u64,
    toggle: bool,
    /// Set at the list's submission: the run's submission ordinal, the
    /// list's place in it, the frame.
    submission: u64,
    in_submission: u32,
    frame: u64,
    full: bool,
    copies: Vec<TexCopy>,
    consts: Vec<ConstRange>,
}

#[derive(Default)]
struct Frame {
    frame: u64,
    /// Submission ordinals at the title's heap flips, at its present, and
    /// after the host's present.
    flips: Vec<u64>,
    present: Option<u64>,
    host_present: Option<u64>,
    execs: Vec<Exec>,
    /// Executions counted only: program, count, first and last submission.
    counted: Vec<(String, u64, u64, u64)>,
}

#[derive(Default)]
struct Frames {
    ring: VecDeque<Frame>,
    toggle: VecDeque<Frame>,
}

fn frame_in(frames: &mut VecDeque<Frame>, frame: u64) -> &mut Frame {
    let at = match frames.iter().rposition(|f| f.frame == frame) {
        Some(at) => at,
        None => {
            let at = frames.iter().rposition(|f| f.frame < frame).map_or(0, |i| i + 1);
            frames.insert(at, Frame { frame, ..Frame::default() });
            at
        }
    };
    &mut frames[at]
}

static FRAMES: Mutex<Frames> = Mutex::new(Frames { ring: VecDeque::new(), toggle: VecDeque::new() });
/// Watched executions of lists not yet submitted, by list id.
static PENDING: Mutex<Option<HashMap<u64, Vec<Exec>>>> = Mutex::new(None);
static NEXT: AtomicU64 = AtomicU64::new(1);
/// Per watched entry: the frame and the executions of it so far.
static FIRSTS: Mutex<Vec<(u64, u32)>> = Mutex::new(Vec::new());

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ----------------------------------------------------------------------------
// The card's side: the ring and the pool

struct Ring {
    buffer: ID3D12Resource,
    cap: u64,
    head: u64,
}

struct Entry {
    offset: u64,
    len: u64,
    record_frame: u64,
    tail: String,
    head: Option<[u32; 5]>,
    ordinal: Option<u64>,
    path: Option<PathBuf>,
    dropped: bool,
}

struct Chunk {
    buffer: ID3D12Resource,
    used: u64,
    /// Taken from the free chunks, and not given back yet.
    busy: bool,
    /// The frame it was sealed at (no copy goes in after).
    sealed: Option<u64>,
    writing: bool,
    entries: Vec<Entry>,
}

#[derive(Default)]
struct Alloc {
    /// The frame (at recording) the per-frame caps count.
    frame: u64,
    copies: u32,
    consts: u32,
    /// Host textures copied as inputs this frame: the execution and place.
    inputs: HashMap<usize, (u64, String)>,
    ring: Option<Ring>,
    ring_failed: bool,
    frozen: bool,
    chunks: Vec<Chunk>,
    current: Option<usize>,
    /// The current frame's toggle copies are dropped.
    dropped_now: bool,
    /// Frames (at recording) whose toggle copies were dropped.
    dropped: Vec<u64>,
    /// Asset textures copied this session: (resource, host texture).
    assets: HashMap<(usize, usize), (u64, String)>,
}

static ALLOC: Mutex<Option<Alloc>> = Mutex::new(None);

fn with_alloc<R>(f: impl FnOnce(&mut Alloc) -> R) -> R {
    let mut a = lock(&ALLOC);
    f(a.get_or_insert_with(Alloc::default))
}

/// The caps, the inputs copied and the toggle's chunk are a frame's; a
/// thread still recording for the frame before (lists straddle a present)
/// counts into the newer one.
fn frame_turn(a: &mut Alloc, frame: u64) {
    if frame <= a.frame {
        return;
    }
    a.frame = frame;
    a.copies = 0;
    a.consts = 0;
    a.inputs.clear();
    a.dropped_now = false;
    seal(a);
}

fn seal(a: &mut Alloc) {
    if let Some(c) = a.current.take() {
        a.chunks[c].sealed = Some(crate::queue::presented());
    }
}

fn buffer(kind: D3D12_HEAP_TYPE, size: u64, state: D3D12_RESOURCE_STATES) -> Option<ID3D12Resource> {
    let host = crate::host::host()?;
    let heap = D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain creation.
    unsafe { host.device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut made) }.ok()?;
    made.inspect(|b| crate::hostmem::committed(crate::hostmem::Pool::Diagnostics, &heap, b))
}

/// Room for `len` bytes of a copy recorded at `record_frame`: the
/// buffer and the byte the copy goes to, and where that is.
fn alloc(
    a: &mut Alloc,
    len: u64,
    record_frame: u64,
    tail: String,
    head: Option<[u32; 5]>,
) -> Result<(ID3D12Resource, u64, Dest), &'static str> {
    let c = config().ok_or("off")?;
    if a.frozen {
        return Err("the ring was being saved");
    }
    if TOGGLE.load(Relaxed) {
        if a.dropped_now {
            return Err("the frame's copies were dropped");
        }
        if len > c.chunk {
            return Err("larger than a chunk of the pool");
        }
        let waiting: u64 = a.chunks.iter().filter(|ch| ch.busy && ch.sealed.is_some()).map(|ch| ch.used).sum();
        let fits = a.current.is_some_and(|i| a.chunks[i].used.next_multiple_of(ALIGN) + len <= c.chunk);
        let behind = waiting + QUEUED.load(Relaxed) > c.backlog;
        if !fits {
            seal(a);
            let free = if behind { None } else { a.chunks.iter().position(|ch| !ch.busy) };
            match free {
                Some(i) => {
                    a.chunks[i].busy = true;
                    a.chunks[i].used = 0;
                    a.current = Some(i);
                }
                None => {
                    drop_frame(a, record_frame);
                    return Err(if behind { "the writer was behind" } else { "the pool was empty" });
                }
            }
        } else if behind {
            drop_frame(a, record_frame);
            return Err("the writer was behind");
        }
        let i = a.current.ok_or("no chunk")?;
        let ch = &mut a.chunks[i];
        let offset = ch.used.next_multiple_of(ALIGN);
        ch.used = offset + len;
        ch.entries.push(Entry { offset, len, record_frame, tail, head, ordinal: None, path: None, dropped: false });
        return Ok((ch.buffer.clone(), offset, Dest::Pool { chunk: i, offset }));
    }
    if a.ring.is_none() && !a.ring_failed {
        a.ring = buffer(D3D12_HEAP_TYPE_DEFAULT, c.ring, D3D12_RESOURCE_STATE_COMMON).map(|buffer| Ring { buffer, cap: c.ring, head: 0 });
        a.ring_failed = a.ring.is_none();
        if a.ring_failed {
            tracing::warn!("pass recorder: no ring of {} MiB on the card; nothing is recorded into it", c.ring >> 20);
        }
    }
    let ring = a.ring.as_mut().ok_or("no ring")?;
    if len > ring.cap / 2 {
        return Err("larger than half the ring");
    }
    let mut pos = ring.head.next_multiple_of(ALIGN);
    if pos % ring.cap + len > ring.cap {
        pos = pos.next_multiple_of(ring.cap);
    }
    ring.head = pos + len;
    add(at::RING_BYTES, len);
    Ok((ring.buffer.clone(), pos % ring.cap, Dest::Ring { pos, len }))
}

fn drop_frame(a: &mut Alloc, record_frame: u64) {
    a.dropped_now = true;
    if !a.dropped.contains(&record_frame) {
        a.dropped.push(record_frame);
        add(at::TOGGLE_DROPPED, 1);
    }
    for ch in a.chunks.iter_mut().filter(|ch| ch.busy) {
        for e in ch.entries.iter_mut().filter(|e| e.record_frame == record_frame) {
            e.dropped = true;
        }
    }
}

// ----------------------------------------------------------------------------
// Recording, on the title's recording threads

/// A view a table of the bound pipeline names: the stage, root parameter,
/// entry and the title's record.
pub(crate) struct Named {
    pub(crate) stage: &'static str,
    pub(crate) slot: u8,
    pub(crate) entry: u32,
    pub(crate) view: View,
}

/// What [`after`] copies of an execution [`before`] took.
pub(crate) struct Token {
    list: u64,
    id: u64,
    record_frame: u64,
    outputs: Vec<(Arc<crate::resource::HostTexture>, String, usize)>,
}

/// The texture a view shows: the title's resource and whether it is
/// unordered access.
fn texture_of(view: &View) -> Option<(usize, bool)> {
    let placed = crate::descriptor::host::placed_texture(view);
    let view = placed.as_ref().unwrap_or(view);
    let texture = |r: &usize| crate::resource::buffer_bytes(*r as This).is_none();
    match view {
        View::Shader(r, _) if texture(r) => Some((*r, false)),
        View::Unordered(r, _, _) if texture(r) => Some((*r, true)),
        _ => None,
    }
}

/// The host texture a use of title texture `resource` reaches: the colour
/// twin for unordered access to a depth texture.
fn host_texture(resource: usize, uav: bool) -> Option<Arc<crate::resource::HostTexture>> {
    const DEPTH_STENCIL: u32 = 0x2;
    let copy = crate::resource::host_copy_made(resource as This)?;
    if uav
        && copy.flags() & DEPTH_STENCIL != 0
        && let Some((_, Some(twin))) = crate::resource::host_side(resource as This)
    {
        return Some(twin.colour.clone());
    }
    Some(copy)
}

/// Before an execution of `p` on `list` (`what`: the command and its
/// counts as recorded), with the views its tables name (`views`), its
/// render targets and its depth target (and whether it writes it). Records
/// what it reads; [`after`] what it wrote.
pub(crate) fn before(
    list: &HostList,
    p: &HostPipeline,
    what: impl FnOnce() -> String,
    views: impl FnOnce() -> Vec<Named>,
    targets: &[usize],
    depth: Option<(usize, bool)>,
) -> Option<Token> {
    let c = config()?;
    let (entry, textures) = watched(p)?;
    add(at::WATCHED, 1);
    let record_frame = crate::queue::presented() + 1;
    let full = {
        let mut firsts = lock(&FIRSTS);
        if firsts.len() < c.watch.len() {
            firsts.resize(c.watch.len(), (0, 0));
        }
        let f = &mut firsts[entry];
        // A thread still recording for the frame before counts into this one.
        if f.0 < record_frame {
            *f = (record_frame, 0);
        }
        f.1 += 1;
        f.1 <= c.first
    };
    let id = NEXT.fetch_add(1, Relaxed);
    let list_id = list.id();
    let program = p.stages.iter().map(|s| format!("{}:{}", s.shader.stage, s.shader.hash)).collect::<Vec<_>>().join(",");
    let toggle = TOGGLE.load(Relaxed);
    let mut exec = Exec {
        id,
        program,
        what: what(),
        list: list_id,
        pos: 0,
        record_frame,
        toggle,
        submission: 0,
        in_submission: 0,
        frame: 0,
        full,
        copies: Vec::new(),
        consts: Vec::new(),
    };
    let mut outputs = Vec::new();
    if full {
        add(at::FULL, 1);
        let named = views();
        let mut waited = false;
        let mut seen: Vec<(u64, u32)> = Vec::new();
        for n in &named {
            if let View::Constant(address, size) = n.view
                && !seen.contains(&(address, size))
            {
                seen.push((address, size));
                let place = format!("{} t{}+{} cbv", n.stage, n.slot, n.entry);
                constants(list, c, &mut exec, place, address, size, &mut waited);
            }
        }
        if waited {
            // The copies' reads done before the execution may write the bytes.
            crate::barriers::wait(list, crate::barriers::Wait::CopyAfter);
        }
        if textures {
            let mut inputs: Vec<(Arc<crate::resource::HostTexture>, String, usize)> = Vec::new();
            let named_twice = |list: &[(Arc<crate::resource::HostTexture>, String, usize)], tex: &Arc<crate::resource::HostTexture>| {
                list.iter().any(|t| Arc::ptr_eq(&t.0, tex))
            };
            for n in &named {
                let Some((resource, uav)) = texture_of(&n.view) else { continue };
                let Some(tex) = host_texture(resource, uav) else { continue };
                let place = format!("{} t{}+{} {}", n.stage, n.slot, n.entry, if uav { "uav" } else { "srv" });
                if !named_twice(&inputs, &tex) {
                    inputs.push((tex.clone(), place.clone(), resource));
                }
                if uav && !named_twice(&outputs, &tex) {
                    outputs.push((tex, place, resource));
                }
            }
            for (i, &t) in targets.iter().enumerate().filter(|(_, t)| **t != 0) {
                if let Some(tex) = crate::resource::host_copy_made(t as This) {
                    outputs.push((tex, format!("target {i}"), t));
                }
            }
            if let Some((d, written)) = depth.filter(|d| d.0 != 0)
                && let Some(tex) = crate::resource::host_copy_made(d as This)
            {
                if written {
                    outputs.push((tex, "depth".to_owned(), d));
                } else {
                    inputs.push((tex, "depth (tested)".to_owned(), d));
                }
            }
            for (tex, place, resource) in inputs {
                let copy = texture(list, c, &tex, "in", place, resource, id, record_frame);
                exec.copies.push(copy);
            }
        }
    } else {
        add(at::COUNTED, 1);
    }
    let mut pending = lock(&PENDING);
    let execs = pending.get_or_insert_with(HashMap::new).entry(list_id).or_default();
    exec.pos = execs.len() as u32;
    execs.push(exec);
    drop(pending);
    Some(Token { list: list_id, id, record_frame, outputs })
}

/// The title's clear of `resource` on `list` (`what`: its value and
/// rectangles), a line among the list's recorded executions with no copy
/// and no constants. A texture a watched execution reads may have been
/// written by none of them: a clear between two of them is the write the
/// copies cannot show, and its line places it.
pub(crate) fn clear(list: &HostList, resource: usize, what: impl FnOnce() -> String) {
    if config().is_none() {
        return;
    }
    let list_id = list.id();
    let mut exec = Exec {
        id: NEXT.fetch_add(1, Relaxed),
        program: format!("clear:{resource:#x}"),
        what: what(),
        list: list_id,
        pos: 0,
        record_frame: crate::queue::presented() + 1,
        toggle: TOGGLE.load(Relaxed),
        submission: 0,
        in_submission: 0,
        frame: 0,
        full: true,
        copies: Vec::new(),
        consts: Vec::new(),
    };
    let mut pending = lock(&PENDING);
    let execs = pending.get_or_insert_with(HashMap::new).entry(list_id).or_default();
    exec.pos = execs.len() as u32;
    execs.push(exec);
}

/// After the execution [`before`] gave `token` for: copies of what it wrote.
pub(crate) fn after(list: &HostList, token: Option<Token>) {
    let Some(token) = token else { return };
    let Some(c) = config() else { return };
    if token.outputs.is_empty() {
        return;
    }
    let copies: Vec<TexCopy> = token
        .outputs
        .iter()
        .map(|(tex, place, resource)| texture(list, c, tex, "out", place.clone(), *resource, token.id, token.record_frame))
        .collect();
    let mut pending = lock(&PENDING);
    if let Some(e) = pending.as_mut().and_then(|p| p.get_mut(&token.list)).and_then(|v| v.iter_mut().rev().find(|e| e.id == token.id)) {
        e.copies.extend(copies);
    }
}

fn file_word(place: &str) -> String {
    place.chars().map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' }).collect()
}

/// Block-compressed formats (4x4 texel blocks).
fn compressed(format: u32) -> bool {
    matches!(format, 70..=84 | 94..=99)
}

/// The box of a texture `w` x `h` the crop takes: x, y, w, h.
fn crop_box(c: &Config, w: u32, h: u32, block: bool, depth_stencil: bool) -> [u32; 4] {
    let Some(f) = c.crop else { return [0, 0, w, h] };
    if depth_stencil || w < CROP_MIN || h < CROP_MIN {
        return [0, 0, w, h];
    }
    let mut x = ((f[0] * w as f32) as u32).min(w - 1);
    let mut y = ((f[1] * h as f32) as u32).min(h - 1);
    let mut bw = ((f[2] * w as f32).ceil() as u32).clamp(1, w - x);
    let mut bh = ((f[3] * h as f32).ceil() as u32).clamp(1, h - y);
    if block {
        x &= !3;
        y &= !3;
        bw = bw.next_multiple_of(4).min(w - x);
        bh = bh.next_multiple_of(4).min(h - y);
    }
    [x, y, bw, bh]
}

/// Records a copy of subresource 0 of `tex` (in the layout the list's last
/// use of it needs, `crate::barriers::read_first`) on `list`, into the
/// ring or the pool.
#[allow(clippy::too_many_arguments)]
fn texture(
    list: &HostList,
    c: &Config,
    tex: &Arc<crate::resource::HostTexture>,
    role: &'static str,
    place: String,
    resource: usize,
    exec: u64,
    record_frame: u64,
) -> TexCopy {
    let host = Arc::as_ptr(tex) as usize;
    // SAFETY: a live texture.
    let d = unsafe { tex.texture.GetDesc() };
    let three = d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
    let depth = if three { u32::from(d.DepthOrArraySize) } else { 1 };
    let mut copy = TexCopy {
        role,
        place,
        resource,
        host,
        format: d.Format.0 as u32,
        footprint: 0,
        size: [d.Width as u32, d.Height, u32::from(d.DepthOrArraySize)],
        boxed: [0, 0, d.Width as u32, d.Height],
        pitch: 0,
        rows: 0,
        state: 0,
        outcome: Outcome::Refused("not copied"),
    };
    let refuse = |mut copy: TexCopy, why: &'static str, counter: usize| {
        add(counter, 1);
        copy.outcome = Outcome::Refused(why);
        copy
    };
    if d.SampleDesc.Count > 1 || d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        return refuse(copy, "multisampled or a buffer", at::KIND);
    }
    let Some(state) = list.last_use(tex) else {
        return refuse(copy, "the list has no use of it", at::STATE);
    };
    copy.state = state;
    let toggle = TOGGLE.load(Relaxed);
    // Copied once a frame as an input, once a session as an asset texture
    // (one the host neither renders to nor writes) in the toggle.
    let asset = toggle && tex.title_written();
    {
        let earlier = with_alloc(|a| {
            frame_turn(a, record_frame);
            if asset && let Some(s) = a.assets.get(&(resource, host)) {
                return Some((s.clone(), true));
            }
            if role == "in" && let Some(s) = a.inputs.get(&host) {
                return Some((s.clone(), false));
            }
            None
        });
        if let Some(((e, p), was_asset)) = earlier {
            add(if was_asset { at::ASSET } else { at::SAME }, 1);
            copy.outcome = Outcome::Same(e, p);
            return copy;
        }
    }
    const DEPTH_STENCIL: u32 = 0x2;
    let depth_stencil = d.Flags.0 as u32 & DEPTH_STENCIL != 0;
    // A depth texture is copied whole (the crop cannot take a box of one):
    // tens of megabytes a copy, left out with `LARP_RECORD_DEPTH=0`.
    if depth_stencil && !c.depth {
        return refuse(copy, "depth textures are left out", at::KIND);
    }
    copy.boxed = crop_box(c, d.Width as u32, d.Height, compressed(copy.format), depth_stencil);
    let whole = copy.boxed == [0, 0, d.Width as u32, d.Height];
    let Some(host_device) = crate::host::host() else {
        return refuse(copy, "no host", at::KIND);
    };
    let shape = D3D12_RESOURCE_DESC {
        Width: u64::from(copy.boxed[2]),
        Height: copy.boxed[3],
        DepthOrArraySize: if three { d.DepthOrArraySize } else { 1 },
        MipLevels: 1,
        Alignment: 0,
        ..d
    };
    let mut fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
    let mut rows = 0u32;
    let mut row_bytes = 0u64;
    let mut total = 0u64;
    // SAFETY: outputs for one subresource of a description.
    unsafe {
        host_device.device.GetCopyableFootprints(&shape, 0, 1, 0, Some(&mut fp), Some(&mut rows), Some(&mut row_bytes), Some(&mut total))
    };
    if total == 0 || total == u64::MAX || rows == 0 {
        return refuse(copy, "no footprint", at::KIND);
    }
    copy.footprint = fp.Footprint.Format.0 as u32;
    copy.pitch = fp.Footprint.RowPitch;
    copy.rows = rows * depth;
    let len = u64::from(copy.pitch) * u64::from(copy.rows);
    // Where the title's use that is recorded has it in a layout a copy
    // does not read, there and back around the copy. Under opt-in
    // `LARP_KEEP_SRV_LAYOUT=1`, refuse the copy if subresource 0's layout
    // is not known from this list.
    let Some(moved) = crate::barriers::read_first_in_list(list, tex, state, depth_stencil) else {
        return refuse(copy, "layout unknown under LARP_KEEP_SRV_LAYOUT", at::KIND);
    };
    let tail = copy.tail(exec);
    let header = copy.header();
    let got = with_alloc(|a| {
        frame_turn(a, record_frame);
        if a.copies >= c.copies {
            return Err(("the frame's copies were at the cap", at::CAP));
        }
        let got = alloc(a, len, record_frame, tail, Some(header)).map_err(|why| {
            let counter = match why {
                "the ring was being saved" => at::FROZEN,
                "the frame's copies were dropped" | "the writer was behind" | "the pool was empty" => at::DROPPED,
                _ => at::ROOM,
            };
            (why, counter)
        })?;
        a.copies += 1;
        // An input is copied again after a watched execution wrote it.
        if role == "in" {
            a.inputs.insert(host, (exec, copy.place.clone()));
        } else {
            a.inputs.remove(&host);
        }
        if asset {
            a.assets.insert((resource, host), (exec, copy.place.clone()));
        }
        Ok(got)
    });
    let (into, offset, dest) = match got {
        Ok(got) => got,
        Err((why, counter)) => return refuse(copy, why, counter),
    };
    fp.Offset = offset;
    let boxed = D3D12_BOX {
        left: copy.boxed[0],
        top: copy.boxed[1],
        front: 0,
        right: copy.boxed[0] + copy.boxed[2],
        bottom: copy.boxed[1] + copy.boxed[3],
        back: depth,
    };
    let l = &list.list;
    // SAFETY: an open list; live resources; the destination range is the
    // copy's own (`alloc`), the box inside the subresource.
    unsafe {
        if let Some([read, _]) = &moved {
            crate::barriers::record_textures(l, std::slice::from_ref(read));
        }
        let to = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&into),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fp },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&tex.texture),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        let source_box = if whole { None } else { Some(&boxed as *const D3D12_BOX) };
        l.CopyTextureRegion(&to, 0, 0, 0, &from, source_box);
        if let Some([_, back]) = &moved {
            crate::barriers::record_textures(l, std::slice::from_ref(back));
        }
    }
    add(at::COPIES, 1);
    add(at::COPY_BYTES, len);
    copy.outcome = Outcome::Copied(dest);
    copy
}

/// A table's constant view of `size` bytes at `address`: the title's bytes
/// now, and the card's as the execution reads them if the view is in the
/// fed heap (a copy on the list, behind a wait for everything before it).
fn constants(list: &HostList, c: &Config, exec: &mut Exec, place: String, address: u64, size: u32, waited: &mut bool) {
    let fits = with_alloc(|a| {
        frame_turn(a, exec.record_frame);
        if a.consts >= c.consts {
            return false;
        }
        a.consts += 1;
        true
    });
    if !fits {
        add(at::CONSTS_CAP, 1);
        return;
    }
    add(at::CONSTS, 1);
    let kept = size.min(CONST_MAX);
    add(at::CONSTS_CUT, u64::from(kept < size));
    let mut bind = vec![0u8; kept as usize];
    if !crate::host::read_title(address as *const u8, &mut bind) {
        bind.clear();
    }
    let k = exec.consts.len();
    let card = card_constants(list, exec, k, address, kept, waited);
    match &card {
        Ok(_) => add(at::CARD, 1),
        Err(_) => add(at::CARD_NONE, 1),
    }
    exec.consts.push(ConstRange { place, address, size: kept, view: size, bind, submit: None, card });
}

fn card_constants(list: &HostList, exec: &Exec, k: usize, address: u64, len: u32, waited: &mut bool) -> Result<Dest, &'static str> {
    if len == 0 {
        return Err("no bytes");
    }
    let shadow = crate::heapfeed::holding(address, u64::from(len)).ok_or("not in the fed heap")?;
    let offset = shadow.offset_in(address).ok_or("not in the fed heap's card buffer")?;
    if shadow.left(address) < u64::from(len) {
        return Err("past the fed heap's card buffer");
    }
    let tail = format!("e{}-c{k}-card.bin", exec.id);
    let (into, at, dest) = with_alloc(|a| alloc(a, u64::from(len), exec.record_frame, tail, None))?;
    if !*waited {
        // Whatever wrote the bytes before, done before the copy reads them.
        crate::barriers::wait(list, crate::barriers::Wait::Dump);
        *waited = true;
    }
    // SAFETY: an open list; both buffers are live and the ranges inside
    // them (checked above; the destination is the copy's own).
    unsafe { list.list.CopyBufferRegion(&into, at, &shadow.buffer, offset, u64::from(len)) };
    Ok(dest)
}

// ----------------------------------------------------------------------------
// The submit thread

/// The submission whose lists are being prepared, and how many so far.
static IN_SUBMISSION: Mutex<(u64, u32)> = Mutex::new((0, 0));

/// At the submission of `list` (its steps, `crate::host`): its watched
/// executions get their submission and frame, their constants' bytes now.
pub(crate) fn submitted(list: &HostList) {
    if !on() {
        return;
    }
    let ordinal = crate::host::started();
    let in_submission = {
        let mut s = lock(&IN_SUBMISSION);
        if s.0 != ordinal {
            *s = (ordinal, 0);
        }
        s.1 += 1;
        s.1 - 1
    };
    let Some(mut execs) = lock(&PENDING).as_mut().and_then(|p| p.remove(&list.id())) else {
        return;
    };
    let frame = crate::queue::presented() + 1;
    let folder = session_folder();
    for e in &mut execs {
        e.submission = ordinal;
        e.in_submission = in_submission;
        e.frame = frame;
        for k in &mut e.consts {
            let mut now = vec![0u8; k.size as usize];
            k.submit = crate::host::read_title(k.address as *const u8, &mut now).then_some(now);
        }
        // A toggle's execution after its session ended goes with the ring's.
        e.toggle &= folder.is_some();
    }
    if let Some(folder) = &folder {
        with_alloc(|a| {
            let mut set = |dest: &Dest| {
                if let Dest::Pool { chunk, offset, .. } = *dest
                    && let Some(entry) = a.chunks.get_mut(chunk).and_then(|ch| ch.entries.iter_mut().find(|e| e.offset == offset))
                {
                    entry.ordinal = Some(ordinal);
                    entry.path = Some(folder.join(format!("f{frame}-{}", entry.tail)));
                }
            };
            for e in &execs {
                for t in &e.copies {
                    if let Outcome::Copied(d) = &t.outcome {
                        set(d);
                    }
                }
                for k in &e.consts {
                    if let Ok(d) = &k.card {
                        set(d);
                    }
                }
            }
        });
    }
    let keep = RING_FRAMES;
    let mut frames = lock(&FRAMES);
    for e in execs {
        let into = if e.toggle { &mut frames.toggle } else { &mut frames.ring };
        let f = frame_in(into, frame);
        if e.full {
            f.execs.push(e);
        } else {
            match f.counted.iter_mut().find(|c| c.0 == e.program) {
                Some(c) => {
                    c.1 += 1;
                    c.3 = ordinal;
                }
                None => f.counted.push((e.program, 1, ordinal, ordinal)),
            }
        }
    }
    while frames.ring.len() > keep + 1 {
        frames.ring.pop_front();
    }
}

/// The title's frame heaps flipped (`crate::heapfeed::flipped`).
pub(crate) fn flip() {
    if !on() {
        return;
    }
    let ordinal = crate::host::started();
    let frame = crate::queue::presented() + 1;
    let mut frames = lock(&FRAMES);
    let into = if TOGGLE.load(Relaxed) { &mut frames.toggle } else { &mut frames.ring };
    frame_in(into, frame).flips.push(ordinal);
}

/// The submission ordinal at the title's present, before the host's.
static PRESENT_AT: AtomicU64 = AtomicU64::new(0);

/// At the title's present, before anything of it is sent.
pub(crate) fn present_begins() {
    if on() {
        PRESENT_AT.store(crate::host::started(), Relaxed);
    }
}

// ----------------------------------------------------------------------------
// Keys and triggers

/// F8 (the toggle) pressed, for the next present.
static TOGGLE_ASKED: AtomicBool = AtomicBool::new(false);
/// Continuous recording is on.
static TOGGLE: AtomicBool = AtomicBool::new(false);

/// The recorder's key was pressed (`larp_hle`'s input, F8): start or
/// stop continuous recording.
pub fn key() {
    TOGGLE_ASKED.store(true, Relaxed);
}

struct Saves {
    written: u32,
    armed_at: u64,
}

static SAVES: Mutex<Saves> = Mutex::new(Saves { written: 0, armed_at: 0 });

/// After the title's present of `frame` and the host's: the frame's
/// ordinals, the flash detector, the keys, a save, the toggle's frames.
pub(crate) fn presented(frame: u64) {
    let Some(c) = config() else { return };
    let host_present = crate::host::started();
    {
        let mut frames = lock(&FRAMES);
        let into = if TOGGLE.load(Relaxed) { &mut frames.toggle } else { &mut frames.ring };
        let f = frame_in(into, frame);
        f.present = Some(PRESENT_AT.load(Relaxed));
        f.host_present = Some(host_present);
        // Also where no watched execution is submitted (`submitted` trims
        // too): the ring holds the frames kept and the one in hand.
        while frames.ring.len() > RING_FRAMES + 1 {
            frames.ring.pop_front();
        }
    }
    // What was left on lists never submitted.
    {
        let mut pending = lock(&PENDING);
        if let Some(p) = pending.as_mut() {
            let mut lost = 0;
            p.retain(|_, v| {
                let old = v.last().is_none_or(|e| e.record_frame + GIVE_UP < frame);
                lost += if old { v.len() as u64 } else { 0 };
                !old
            });
            add(at::PENDING_LOST, lost);
        }
    }
    if TOGGLE_ASKED.swap(false, Relaxed) {
        if TOGGLE.load(Relaxed) {
            toggle_off(frame, "F8");
        } else {
            toggle_on(c, frame);
        }
    }
    // LARP_RECORD_AT: once, unless F8 already started one.
    static FIRST_PRESENT: OnceLock<std::time::Instant> = OnceLock::new();
    let since = FIRST_PRESENT.get_or_init(std::time::Instant::now).elapsed().as_secs_f32();
    static AUTO_DONE: AtomicBool = AtomicBool::new(false);
    if let Some(at) = c.at
        && !AUTO_DONE.load(Relaxed)
        && due(at, frame, since)
    {
        AUTO_DONE.store(true, Relaxed);
        if !TOGGLE.load(Relaxed) {
            tracing::info!("pass recorder: LARP_RECORD_AT {at:?} reached at frame {frame}, recording {} frames", c.for_frames);
            toggle_on(c, frame);
        }
    }
    if c.for_frames > 0
        && TOGGLE.load(Relaxed)
        && let Some(first) = lock(&SESSION).as_ref().map(|s| s.first)
        && frame + 1 >= first + c.for_frames
    {
        toggle_off(frame, "LARP_RECORD_FOR");
        tracing::info!("pass recorder: recorded frames {first}..={frame} (LARP_RECORD_FOR)");
    }
    let flash = if c.flash { flash_poll() } else { None };
    if let Some((at_frame, blocks, score)) = flash {
        TRIGGERS[0].fetch_add(1, Relaxed);
        trigger(frame, format!("a flash in frame {at_frame} ({blocks} blocks, score {score:.3}), found at the present of frame {frame}"), at_frame);
    }
    if TOGGLE.load(Relaxed) {
        close_toggle_frames(frame);
        let written = SESSION_WRITTEN.load(Relaxed);
        if written > c.session_cap {
            toggle_off(frame, "the session's bytes on disk reached LARP_RECORD_TOGGLE_GB");
        }
    }
}

/// Whether `LARP_RECORD_AT` is reached at the present of `frame`, `since`
/// seconds after the first present.
fn due(at: At, frame: u64, since: f32) -> bool {
    match at {
        At::Frame(n) => frame >= n,
        At::Seconds(s) => since >= s,
    }
}

fn trigger(frame: u64, why: String, named: u64) {
    let allowed = {
        let mut s = lock(&SAVES);
        let ok = !TOGGLE.load(Relaxed) && s.written < MOST_SAVES && frame >= s.armed_at;
        if ok {
            s.written += 1;
            s.armed_at = frame + REARM;
        }
        ok.then_some(s.written)
    };
    match allowed {
        Some(n) => save(frame, named, n, &why),
        None => {
            if TRIGGERS[1].fetch_add(1, Relaxed) < 16 {
                tracing::debug!("pass recorder: {why}; not saved (no saves left, not re-armed, or continuous recording on)");
            }
        }
    }
}

/// The folder records go under: the run's capture folder, else the data
/// folder, else the working folder.
fn base() -> PathBuf {
    crate::capture::folder()
        .cloned()
        .or_else(|| std::env::var_os("LARP_DATA_DIR").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."))
}

// ----------------------------------------------------------------------------
// The writer

enum Job {
    /// A file: an optional PRB1 header, then the bytes.
    Write(PathBuf, Option<[u32; 5]>, Vec<u8>),
    Append(PathBuf, String),
}

fn writer() -> &'static Mutex<std::sync::mpsc::Sender<Job>> {
    static WRITER: OnceLock<Mutex<std::sync::mpsc::Sender<Job>>> = OnceLock::new();
    WRITER.get_or_init(|| {
        let (send, receive) = std::sync::mpsc::channel::<Job>();
        let spawned = std::thread::Builder::new().name("pass recorder".into()).spawn(move || write_loop(&receive));
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "pass recorder: no writer thread; nothing is saved");
        }
        Mutex::new(send)
    })
}

fn send(job: Job) {
    let bytes = match &job {
        Job::Write(_, _, b) => b.len() as u64,
        Job::Append(_, t) => t.len() as u64,
    };
    QUEUED.fetch_add(bytes, Relaxed);
    add(at::QUEUED_BYTES, bytes);
    if lock(writer()).send(job).is_err() {
        QUEUED.fetch_sub(bytes, Relaxed);
    }
}

fn write_file(path: &Path, head: Option<[u32; 5]>, bytes: &[u8]) -> u64 {
    use std::io::Write;
    let made = std::fs::File::create(path).and_then(|mut f| {
        if let Some(h) = head {
            f.write_all(b"PRB1")?;
            for w in h {
                f.write_all(&w.to_le_bytes())?;
            }
        }
        f.write_all(bytes)
    });
    match made {
        Ok(()) => {
            let n = bytes.len() as u64 + if head.is_some() { 24 } else { 0 };
            add(at::WRITTEN_BYTES, n);
            SESSION_WRITTEN.fetch_add(n, Relaxed);
            n
        }
        Err(e) => {
            static SAID: AtomicU32 = AtomicU32::new(0);
            if SAID.fetch_add(1, Relaxed) < 8 {
                tracing::warn!(error = %e, path = %path.display(), "pass recorder: a file was not written");
            }
            0
        }
    }
}

fn append(path: &Path, text: &str) {
    use std::io::Write;
    let _ = std::fs::OpenOptions::new().create(true).append(true).open(path).and_then(|mut f| f.write_all(text.as_bytes()));
}

/// The writer thread: every job queued, then the chunks that are ready. The
/// jobs come first and all of them, so that a frame's index lines are not
/// kept waiting behind the chunks of the frames before it.
fn write_loop(receive: &std::sync::mpsc::Receiver<Job>) {
    let run = |job: Job| match job {
        Job::Write(path, head, bytes) => {
            write_file(&path, head, &bytes);
            QUEUED.fetch_sub(bytes.len() as u64, Relaxed);
        }
        Job::Append(path, text) => {
            append(&path, &text);
            QUEUED.fetch_sub(text.len() as u64, Relaxed);
        }
    };
    loop {
        match receive.recv_timeout(std::time::Duration::from_millis(4)) {
            Ok(job) => {
                run(job);
                while let Ok(job) = receive.try_recv() {
                    run(job);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        }
        write_chunks();
    }
}

/// The toggle's chunks whose copies have all run on the card (or whose
/// lists were never submitted): written out and given back to the pool.
/// A chunk is written as one file, `pack-<n>.bin`, and each copy in it is a
/// line of the folder's `packs.txt`: the copy's name as the index has it,
/// the pack, the copy's first byte and length in it, and for a texture the
/// five words a `PRB1` header holds. A file for each copy is some two
/// hundred files a frame, and under Proton the writer makes a few hundred a
/// second: the pool then stood full and ten frames in eleven were dropped.
fn write_chunks() {
    use std::fmt::Write;
    static PACKS: AtomicU64 = AtomicU64::new(0);
    let finished = crate::host::finished();
    let now = crate::queue::presented();
    let ready: Vec<(usize, ID3D12Resource, u64, Vec<Entry>)> = with_alloc(|a| {
        let mut ready = Vec::new();
        for (i, ch) in a.chunks.iter_mut().enumerate() {
            let Some(sealed) = ch.sealed else { continue };
            if !ch.busy || ch.writing {
                continue;
            }
            let given_up = now > sealed + GIVE_UP;
            // A dropped copy is still the card's to write until its list ran.
            let done = ch.entries.iter().all(|e| e.ordinal.map_or(given_up, |o| o <= finished));
            if done {
                ch.writing = true;
                ready.push((i, ch.buffer.clone(), ch.used, std::mem::take(&mut ch.entries)));
            }
        }
        ready
    });
    for (i, buffer, used, entries) in ready {
        let mut data = std::ptr::null_mut();
        let range = D3D12_RANGE { Begin: 0, End: used as usize };
        // SAFETY: a read-back buffer whose copies have run.
        let mapped = unsafe { buffer.Map(0, Some(&range), Some(&mut data)) }.is_ok() && !data.is_null();
        let pack = format!("pack-{}.bin", PACKS.fetch_add(1, Relaxed));
        let mut lines = String::new();
        let mut folder = None;
        for e in &entries {
            match (&e.path, mapped && !e.dropped && e.ordinal.is_some_and(|o| o <= finished)) {
                (Some(path), true) => {
                    let name = path.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned());
                    let _ = write!(lines, "{name} {pack} {} {}", e.offset, e.len);
                    for w in e.head.iter().flatten() {
                        let _ = write!(lines, " {w}");
                    }
                    lines.push('\n');
                    folder = folder.or(path.parent());
                }
                _ => add(at::LOST, u64::from(!e.dropped)),
            }
        }
        if let Some(folder) = folder {
            // SAFETY: the mapped range (a line was written only if mapped).
            let bytes = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), used as usize) };
            if write_file(&folder.join(&pack), None, bytes) > 0 {
                append(&folder.join("packs.txt"), &lines);
            }
        }
        if mapped {
            // SAFETY: mapped above; nothing written.
            unsafe { buffer.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 })) };
        }
        with_alloc(|a| {
            let ch = &mut a.chunks[i];
            (ch.used, ch.busy, ch.sealed, ch.writing) = (0, false, None, false);
        });
    }
}

// ----------------------------------------------------------------------------
// The ring's save

/// The list a save reads the ring back with, and the read-back buffer.
struct Saver {
    list: HostList,
    staging: ID3D12Resource,
}

// SAFETY: the host's objects are free-threaded (as `crate::host::Host`'s,
// which holds lists likewise); the list is used under the lock alone.
unsafe impl Send for Saver {}

static SAVER: Mutex<Option<Saver>> = Mutex::new(None);

fn save(frame: u64, named: u64, n: u32, why: &str) {
    let started = std::time::Instant::now();
    let frames: Vec<Frame> = {
        let mut all = lock(&FRAMES);
        let n = all.ring.iter().take_while(|f| f.frame <= frame).count();
        all.ring.drain(..n).collect()
    };
    let (ring, head, cap) = match with_alloc(|a| {
        a.frozen = true;
        a.ring.as_ref().map(|r| (r.buffer.clone(), r.head, r.cap))
    }) {
        Some(r) => r,
        None => {
            with_alloc(|a| a.frozen = false);
            tracing::debug!("pass recorder: {why}; nothing in the ring to save");
            return;
        }
    };
    let folder = base().join(format!("record-{named}-{n}"));
    if let Err(e) = std::fs::create_dir_all(&folder) {
        with_alloc(|a| a.frozen = false);
        tracing::warn!(error = %e, folder = %folder.display(), "pass recorder: no folder for the save");
        return;
    }
    // The ring's copies still there: (byte in the ring, bytes, file, header).
    let mut reads: Vec<(u64, u64, PathBuf, Option<[u32; 5]>)> = Vec::new();
    let valid = |pos: u64| head <= pos + cap;
    for f in &frames {
        for e in &f.execs {
            for t in &e.copies {
                if let Outcome::Copied(Dest::Ring { pos, len }) = t.outcome
                    && valid(pos)
                {
                    reads.push((pos % cap, len, folder.join(format!("f{}-{}", e.frame, t.tail(e.id))), Some(t.header())));
                }
            }
            for (k, c) in e.consts.iter().enumerate() {
                if let Ok(Dest::Ring { pos, len }) = c.card
                    && valid(pos)
                {
                    reads.push((pos % cap, len, folder.join(format!("f{}-e{}-c{k}-card.bin", e.frame, e.id)), None));
                }
            }
        }
    }
    let total: u64 = reads.iter().map(|r| r.1).sum();
    let read = read_back(&ring, &reads);
    with_alloc(|a| a.frozen = false);
    let index = index_text(&frames, "ring save", why, Some((&|pos: u64| valid(pos)) as &dyn Fn(u64) -> bool), &[]);
    send(Job::Write(folder.join("index.txt"), None, index.into_bytes()));
    for f in &frames {
        constant_files(&folder, f);
    }
    TRIGGERS[2].fetch_add(1, Relaxed);
    tracing::debug!(
        "pass recorder: {why}: saved {} frames ({}..{}) to {}: {} of {} copies read back from the ring ({} MiB), the \
         title held {:.1} ms",
        frames.len(),
        frames.first().map_or(0, |f| f.frame),
        frames.last().map_or(0, |f| f.frame),
        folder.display(),
        read,
        reads.len(),
        total >> 20,
        started.elapsed().as_secs_f64() * 1e3,
    );
}

/// Reads `reads` back from `ring` in batches through the read-back buffer,
/// each batch a list run and waited for; hands the bytes to the writer.
/// The copies read back.
fn read_back(ring: &ID3D12Resource, reads: &[(u64, u64, PathBuf, Option<[u32; 5]>)]) -> usize {
    let Some(host) = crate::host::host() else { return 0 };
    let mut saver = lock(&SAVER);
    if saver.is_none() {
        let list = host.new_closed_list_for(false).ok();
        let staging = buffer(D3D12_HEAP_TYPE_READBACK, STAGING, D3D12_RESOURCE_STATE_COPY_DEST);
        if let (Some(list), Some(staging)) = (list, staging) {
            *saver = Some(Saver { list, staging });
        }
    }
    let Some(s) = saver.as_ref() else {
        tracing::warn!("pass recorder: no list or read-back buffer for a save");
        return 0;
    };
    let mut done = 0;
    let mut i = 0;
    while i < reads.len() {
        // A batch: what fits the staging buffer; a copy larger than it alone,
        // through a buffer of its own.
        let mut end = i;
        let mut used = 0u64;
        while end < reads.len() && used.next_multiple_of(ALIGN) + reads[end].1 <= STAGING {
            used = used.next_multiple_of(ALIGN) + reads[end].1;
            end += 1;
        }
        let own = (end == i).then(|| buffer(D3D12_HEAP_TYPE_READBACK, reads[i].1, D3D12_RESOURCE_STATE_COPY_DEST)).flatten();
        if end == i {
            end = i + 1;
            if own.is_none() {
                i = end;
                continue;
            }
        }
        let into = own.as_ref().unwrap_or(&s.staging);
        s.list.reset();
        let mut at = Vec::with_capacity(end - i);
        let mut offset = 0u64;
        for r in &reads[i..end] {
            offset = offset.next_multiple_of(ALIGN);
            // SAFETY: an open list; live buffers; ranges inside both.
            unsafe { s.list.list.CopyBufferRegion(into, offset, ring, r.0, r.1) };
            at.push(offset);
            offset += r.1;
        }
        s.list.note_gpu_work();
        s.list.close();
        host.execute(&[&s.list]);
        let mut data = std::ptr::null_mut();
        let range = D3D12_RANGE { Begin: 0, End: offset as usize };
        // SAFETY: the list was waited for; the mapping spans its copies.
        if unsafe { into.Map(0, Some(&range), Some(&mut data)) }.is_ok() && !data.is_null() {
            for (r, &o) in reads[i..end].iter().zip(&at) {
                // SAFETY: inside the mapped range.
                let bytes = unsafe { std::slice::from_raw_parts(data.cast::<u8>().add(o as usize), r.1 as usize) }.to_vec();
                send(Job::Write(r.2.clone(), r.3, bytes));
                done += 1;
            }
            // SAFETY: mapped above; nothing written.
            unsafe { into.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 })) };
        }
        i = end;
    }
    done
}

/// The constants' title bytes of frame `f`'s executions, as raw files.
/// A frame's constants as the title had them at the bind and at the
/// submission: one file, `f<frame>-consts.bin`, each range a line of
/// `packs.txt` as a chunk's copies are ([`write_chunks`]).
fn constant_files(folder: &Path, f: &Frame) {
    use std::fmt::Write;
    let pack = format!("f{}-consts.bin", f.frame);
    let (mut bytes, mut lines) = (Vec::new(), String::new());
    let mut put = |name: String, b: &[u8]| {
        let _ = writeln!(lines, "{name} {pack} {} {}", bytes.len(), b.len());
        bytes.extend_from_slice(b);
    };
    for e in &f.execs {
        for (k, c) in e.consts.iter().enumerate() {
            if !c.bind.is_empty() {
                put(format!("f{}-e{}-c{k}-bind.bin", e.frame, e.id), &c.bind);
            }
            if let Some(s) = &c.submit {
                put(format!("f{}-e{}-c{k}-submit.bin", e.frame, e.id), s);
            }
        }
    }
    if !bytes.is_empty() {
        send(Job::Write(folder.join(&pack), None, bytes));
        send(Job::Append(folder.join("packs.txt"), lines));
    }
}

/// The index's text for `frames`. `valid`: for the ring, whether a copy at
/// a stream position is still there; `dropped`: for the toggle, the frames
/// (at recording) whose copies were dropped.
fn index_text(frames: &[Frame], kind: &str, why: &str, valid: Option<&dyn Fn(u64) -> bool>, dropped: &[u64]) -> String {
    use std::fmt::Write;
    let mut t = String::new();
    if !kind.is_empty() {
        let _ = writeln!(t, "# pass record: {kind}; {why}");
        let _ = writeln!(
            t,
            "# watched: {}",
            config().map_or(String::new(), |c| c
                .watch
                .iter()
                .map(|w| format!("{}{}", w.prefix, if w.textures { "" } else { ":c" }))
                .collect::<Vec<_>>()
                .join(" "))
        );
        let _ = writeln!(
            t,
            "# lines: frame <n> flips <ordinals> present <ordinal> host-present <ordinal>; exec <id> frame <n> submission \
             <ordinal> list-in-submission <k> list <id> pos <p> recorded-at-frame <n> program <stage:hash,...> what <command> \
             (a clear by the title: program clear:<title resource>, what its value); \
             copy (file <name>|same-as exec <id> place <place>|refused <why>) role in|out place <place> resource <title> \
             host <host texture> format <texture format> footprint <format> size <w>x<h>x<d> box <x>,<y>,<w>,<h> pitch <p> \
             rows <r> state <hex>; constants place <place> address <hex> bytes <kept> view <size> bind <file|-> submission \
             <file|-> card (<file>|- <why>); counted <program> <count> submissions <first>..<last>"
        );
        let _ = writeln!(
            t,
            "# files: a name that is no file of the folder is a line of packs.txt: <name> <file> <first byte> <bytes>, and \
             for a texture <box w> <box h> <footprint format> <pitch> <rows>"
        );
    }
    let name = |e: &Exec, d: &Dest, tail: String| -> String {
        let there = match (d, valid) {
            (Dest::Ring { pos, .. }, Some(v)) => v(*pos),
            // Recorded for continuous recording that ended before its list's
            // submission: never written.
            (Dest::Pool { .. }, Some(_)) => false,
            _ => true,
        };
        let dropped_here = dropped.contains(&e.record_frame);
        if dropped_here {
            "- dropped (the frame's copies were dropped)".to_owned()
        } else if there {
            format!("f{}-{tail}", e.frame)
        } else {
            "- lost (overwritten in the ring, or recorded for continuous recording that had ended)".to_owned()
        }
    };
    for f in frames {
        let flips: Vec<String> = f.flips.iter().map(u64::to_string).collect();
        let _ = writeln!(
            t,
            "frame {} flips {} present {} host-present {}",
            f.frame,
            if flips.is_empty() { "-".to_owned() } else { flips.join(",") },
            f.present.map_or("-".to_owned(), |o| o.to_string()),
            f.host_present.map_or("-".to_owned(), |o| o.to_string()),
        );
        let mut execs: Vec<&Exec> = f.execs.iter().collect();
        execs.sort_by_key(|e| (e.submission, e.in_submission, e.pos));
        for e in execs {
            let _ = writeln!(
                t,
                "exec {} frame {} submission {} list-in-submission {} list {} pos {} recorded-at-frame {} program {} what {}",
                e.id, e.frame, e.submission, e.in_submission, e.list, e.pos, e.record_frame, e.program, e.what
            );
            for c in &e.copies {
                let file = match &c.outcome {
                    Outcome::Copied(d) => {
                        let n = name(e, d, c.tail(e.id));
                        if n.starts_with('-') { n } else { format!("file {n}") }
                    }
                    Outcome::Same(x, p) => format!("same-as exec {x} place {p}"),
                    Outcome::Refused(why) => format!("refused {why}"),
                };
                let _ = writeln!(
                    t,
                    "  copy {file} role {} place {} resource {:#x} host {:#x} format {} footprint {} size {}x{}x{} box {},{},{},{} \
                     pitch {} rows {} state {:#x}",
                    c.role,
                    c.place,
                    c.resource,
                    c.host,
                    c.format,
                    c.footprint,
                    c.size[0],
                    c.size[1],
                    c.size[2],
                    c.boxed[0],
                    c.boxed[1],
                    c.boxed[2],
                    c.boxed[3],
                    c.pitch,
                    c.rows,
                    c.state,
                );
            }
            for (k, c) in e.consts.iter().enumerate() {
                let card = match &c.card {
                    Ok(d) => name(e, d, format!("e{}-c{k}-card.bin", e.id)),
                    Err(why) => format!("- {why}"),
                };
                let _ = writeln!(
                    t,
                    "  constants place {} address {:#x} bytes {} view {} bind {} submission {} card {card}",
                    c.place,
                    c.address,
                    c.size,
                    c.view,
                    if c.bind.is_empty() { "- (not readable)".to_owned() } else { format!("f{}-e{}-c{k}-bind.bin", e.frame, e.id) },
                    if c.submit.is_some() { format!("f{}-e{}-c{k}-submit.bin", e.frame, e.id) } else { "- (not readable)".to_owned() },
                );
            }
        }
        for (program, n, first, last) in &f.counted {
            let _ = writeln!(t, "counted {program} {n} submissions {first}..{last}");
        }
    }
    t
}

// ----------------------------------------------------------------------------
// The toggle

struct Session {
    folder: PathBuf,
    first: u64,
}

static SESSION: Mutex<Option<Session>> = Mutex::new(None);
static SESSION_WRITTEN: AtomicU64 = AtomicU64::new(0);

fn session_folder() -> Option<PathBuf> {
    lock(&SESSION).as_ref().map(|s| s.folder.clone())
}

fn toggle_on(c: &Config, frame: u64) {
    let first = frame + 1;
    let folder = base().join(format!("record-toggle-{first}"));
    if let Err(e) = std::fs::create_dir_all(&folder) {
        tracing::warn!(error = %e, folder = %folder.display(), "pass recorder: no folder for continuous recording");
        return;
    }
    let made = with_alloc(|a| {
        let want = (c.pool / c.chunk).max(2) as usize;
        while a.chunks.len() < want {
            match buffer(D3D12_HEAP_TYPE_READBACK, c.chunk, D3D12_RESOURCE_STATE_COPY_DEST) {
                Some(buffer) => a.chunks.push(Chunk { buffer, used: 0, busy: false, sealed: None, writing: false, entries: Vec::new() }),
                None => break,
            }
        }
        a.assets.clear();
        a.dropped.clear();
        a.dropped_now = false;
        a.chunks.len()
    });
    if made == 0 {
        tracing::warn!("pass recorder: no read-back buffers for continuous recording");
        return;
    }
    SESSION_WRITTEN.store(0, Relaxed);
    let header = index_text(&[], "continuous recording", &format!("from frame {first}"), None, &[]);
    send(Job::Write(folder.join("index.txt"), None, header.into_bytes()));
    *lock(&SESSION) = Some(Session { folder: folder.clone(), first });
    // Writer started before any chunk is sealed.
    let _ = writer();
    TOGGLE.store(true, Relaxed);
    tracing::debug!(
        "pass recorder: continuous recording on from frame {first} into {} ({made} read-back chunks of {} MiB)",
        folder.display(),
        c.chunk >> 20
    );
}

fn toggle_off(frame: u64, why: &str) {
    TOGGLE.store(false, Relaxed);
    with_alloc(seal);
    // The frames left: closed as they are (their executions were recorded
    // before the toggle went off).
    close_toggle_frames(u64::MAX);
    let s = lock(&SESSION).take();
    if let Some(s) = s {
        tracing::debug!(
            "pass recorder: continuous recording off at frame {frame} ({why}): frames {}..{frame} in {}, {} MiB written so \
             far (the writer finishes the rest)",
            s.first,
            s.folder.display(),
            SESSION_WRITTEN.load(Relaxed) >> 20,
        );
    }
}

/// The toggle's frames up to `upto`, all of whose lists were submitted: their
/// lines appended to the session's index, their constants written.
fn close_toggle_frames(upto: u64) {
    let Some(folder) = session_folder() else { return };
    let closing: Vec<Frame> = {
        let mut frames = lock(&FRAMES);
        let n = frames.toggle.iter().take_while(|f| f.frame <= upto).count();
        frames.toggle.drain(..n).collect()
    };
    if closing.is_empty() {
        return;
    }
    add(at::TOGGLE_FRAMES, closing.len() as u64);
    let dropped = with_alloc(|a| a.dropped.clone());
    let text = index_text(&closing, "", "", None, &dropped);
    send(Job::Append(folder.join("index.txt"), text));
    for f in &closing {
        constant_files(&folder, f);
    }
}

// ----------------------------------------------------------------------------
// The flash detector

struct Slot {
    buffer: ID3D12Resource,
    bytes: u64,
    frame: u64,
    /// The submission that copies the rows (0: not sent yet).
    ordinal: u64,
    pending: bool,
    width: u32,
    format: u32,
    stride: u64,
}

#[derive(Default)]
struct Rows {
    slots: Vec<Slot>,
    /// The slot the present in hand recorded into.
    last: Option<usize>,
    /// Block means of the latest frames read, in frame order.
    history: VecDeque<(u64, Vec<f32>)>,
    said: bool,
}

static ROWS: Mutex<Option<Rows>> = Mutex::new(None);
/// Read-back slots for the presented rows: a present's rows are read when
/// its copy has run, up to this many presents later.
const SLOTS: usize = 4;

fn bytes_per_texel(format: u32) -> Option<u64> {
    match format {
        24 | 28 | 29 | 87 | 91 => Some(4),
        10 => Some(8),
        _ => None,
    }
}

/// In the host's present list, with `texture` (the presented picture)
/// where a copy reads it: every Nth row copied into a read-back slot.
/// Whether it was.
pub(crate) fn rows(list: &ID3D12GraphicsCommandList, texture: &ID3D12Resource, frame: u64) -> bool {
    if !config().is_some_and(|c| c.flash) {
        return false;
    }
    // SAFETY: a live texture.
    let d = unsafe { texture.GetDesc() };
    let format = d.Format.0 as u32;
    let mut guard = lock(&ROWS);
    let r = guard.get_or_insert_with(Rows::default);
    r.last = None;
    let Some(bpp) = bytes_per_texel(format) else {
        if !r.said {
            r.said = true;
            tracing::warn!(format, "pass recorder: the flash detector does not read this presented format; it is off");
        }
        return false;
    };
    let (width, height) = (d.Width as u32, d.Height);
    if height < FLASH_ROWS {
        return false;
    }
    let stride = (u64::from(width) * bpp).next_multiple_of(ALIGN);
    let bytes = stride * u64::from(FLASH_ROWS);
    let fitting = r.slots.iter().position(|s| !s.pending && s.bytes >= bytes);
    let at = match fitting {
        Some(at) => at,
        None => {
            // A new slot, or one too small made again.
            let room = if r.slots.len() < SLOTS { Some(r.slots.len()) } else { r.slots.iter().position(|s| !s.pending) };
            let Some(room) = room else {
                add(at::ROWS_BUSY, 1);
                return false;
            };
            let Some(buffer) = buffer(D3D12_HEAP_TYPE_READBACK, bytes, D3D12_RESOURCE_STATE_COPY_DEST) else { return false };
            let slot = Slot { buffer, bytes, frame, ordinal: 0, pending: false, width, format, stride };
            if room == r.slots.len() {
                r.slots.push(slot);
            } else {
                r.slots[room] = slot;
            }
            room
        }
    };
    let s = &mut r.slots[at];
    (s.frame, s.ordinal, s.pending, s.width, s.format, s.stride) = (frame, 0, true, width, format, stride);
    for i in 0..FLASH_ROWS {
        let y = (2 * i + 1) * height / (2 * FLASH_ROWS);
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location does not release.
            pResource: unsafe { std::mem::transmute_copy(&s.buffer) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: stride * u64::from(i),
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: d.Format,
                        Width: width,
                        Height: 1,
                        Depth: 1,
                        RowPitch: stride as u32,
                    },
                },
            },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        let row = D3D12_BOX { left: 0, top: y, front: 0, right: width, bottom: y + 1, back: 1 };
        // SAFETY: an open list; the texture in the copy source state; the
        // row inside it and the slot's range.
        unsafe { list.CopyTextureRegion(&to, 0, 0, 0, &from, Some(&row)) };
    }
    r.last = Some(at);
    add(at::ROWS, 1);
    true
}

/// The present list [`rows`] recorded into was sent: `flown`, the
/// submission it flies as, or 0 if it was run and waited for.
pub(crate) fn rows_sent(recorded: bool, flown: u64) {
    if !recorded {
        return;
    }
    let mut guard = lock(&ROWS);
    if let Some(r) = guard.as_mut()
        && let Some(at) = r.last.take()
    {
        r.slots[at].ordinal = if flown != 0 { flown } else { crate::host::started().max(1) };
    }
}

/// A 16-bit float.
fn half(h: u16) -> f32 {
    let (sign, exp, man) = (u32::from(h >> 15), u32::from((h >> 10) & 0x1f), u32::from(h & 0x3ff));
    let magnitude = match exp {
        0 => man as f32 / 1024.0 / 16384.0,
        31 => f32::INFINITY,
        _ => f32::from_bits(((exp + 112) << 23) | (man << 13)),
    };
    if sign == 1 { -magnitude } else { magnitude }
}

fn luma(format: u32, p: &[u8]) -> f32 {
    match format {
        28 | 29 => (0.2126 * f32::from(p[0]) + 0.7152 * f32::from(p[1]) + 0.0722 * f32::from(p[2])) / 255.0,
        87 | 91 => (0.2126 * f32::from(p[2]) + 0.7152 * f32::from(p[1]) + 0.0722 * f32::from(p[0])) / 255.0,
        24 => {
            let v = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
            let ch = |s: u32| ((v >> s) & 0x3ff) as f32 / 1023.0;
            0.2126 * ch(0) + 0.7152 * ch(10) + 0.0722 * ch(20)
        }
        10 => {
            let h = |i: usize| half(u16::from_le_bytes([p[2 * i], p[2 * i + 1]]));
            0.2126 * h(0) + 0.7152 * h(1) + 0.0722 * h(2)
        }
        _ => 0.0,
    }
}

/// The rows read back so far reduced to block means, and the newest three
/// frames compared: a flash's frame, its blocks and its score.
fn flash_poll() -> Option<(u64, u32, f32)> {
    let finished = crate::host::finished();
    let mut guard = lock(&ROWS);
    let r = guard.as_mut()?;
    let mut read: Vec<(u64, Vec<f32>)> = Vec::new();
    for s in r.slots.iter_mut().filter(|s| s.pending && s.ordinal != 0 && s.ordinal <= finished) {
        s.pending = false;
        let Some(bpp) = bytes_per_texel(s.format) else { continue };
        let mut data = std::ptr::null_mut();
        let len = s.stride * u64::from(FLASH_ROWS);
        let range = D3D12_RANGE { Begin: 0, End: len as usize };
        // SAFETY: the copy has run; the mapping spans the rows.
        if unsafe { s.buffer.Map(0, Some(&range), Some(&mut data)) }.is_err() || data.is_null() {
            continue;
        }
        // SAFETY: mapped above.
        let bytes = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), len as usize) };
        let columns = FLASH_COLUMNS as usize;
        let bands = (FLASH_ROWS / 4) as usize;
        let mut sums = vec![0f32; bands * columns];
        let mut counts = vec![0u32; bands * columns];
        for row in 0..FLASH_ROWS as usize {
            let line = &bytes[row * s.stride as usize..];
            for x in 0..s.width as usize {
                let b = (row / 4) * columns + x * columns / s.width as usize;
                sums[b] += luma(s.format, &line[x * bpp as usize..][..bpp as usize]);
                counts[b] += 1;
            }
        }
        // SAFETY: mapped above; nothing written.
        unsafe { s.buffer.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 })) };
        read.push((s.frame, sums.iter().zip(&counts).map(|(s, &n)| s / n.max(1) as f32).collect()));
    }
    read.sort_by_key(|r| r.0);
    let mut found = None;
    for (frame, means) in read {
        if r.history.back().is_some_and(|h| h.0 + 1 != frame || h.1.len() != means.len()) {
            r.history.clear();
        }
        r.history.push_back((frame, means));
        while r.history.len() > 3 {
            r.history.pop_front();
        }
        if r.history.len() < 3 {
            continue;
        }
        let (a, b, cc) = (&r.history[0].1, &r.history[1].1, &r.history[2].1);
        let mut blocks = 0;
        let mut best = 0f32;
        for i in 0..b.len() {
            let (d1, d2, d3) = ((b[i] - a[i]).abs(), (b[i] - cc[i]).abs(), (a[i] - cc[i]).abs());
            if d3 < AGREE {
                let score = d1.min(d2);
                best = best.max(score);
                if d1 > JUMP && d2 > JUMP {
                    blocks += 1;
                }
            }
        }
        if best > f32::from_bits(BEST.load(Relaxed)) {
            BEST.store(best.to_bits(), Relaxed);
        }
        if blocks >= FLASH_BLOCKS && found.is_none() {
            found = Some((r.history[1].0, blocks, best));
        }
    }
    found
}

// ----------------------------------------------------------------------------
// The report

/// The report's line, per frame.
pub(crate) fn line(frames: f64) {
    if !on() {
        return;
    }
    let n: Vec<u64> = COUNTS.iter().map(|c| c.swap(0, Relaxed)).collect();
    let f = |i: usize| n[i] as f64 / frames;
    let waiting: u64 = with_alloc(|a| a.chunks.iter().filter(|ch| ch.busy && ch.sealed.is_some()).map(|ch| ch.used).sum());
    tracing::debug!(
        "  pass recorder, per frame: {:.1} watched executions, {:.1} in full, {:.1} counted only; texture copies {:.1} \
         ({:.1} MiB), refused {:.2} at the frame's cap, {:.2} for room, {:.2} while saving, {:.2} the list had no use of, {:.2} \
         multisampled or other, {:.2} dropped with their frame; {:.1} inputs copied before this frame, {:.1} asset \
         textures copied before this session; constant ranges {:.1} ({:.2} over the cap, {:.2} cut short), {:.1} read on \
         the card, {:.1} not; ring {:.1} MiB a frame of {} MiB; {:.2} executions on lists never submitted; flash detector: {:.2} \
         frames read, {:.2} with no free slot, largest score {:.3}; triggers since the start: {} flashes, {} not \
         saved, {} saves written; toggle {}: {:.2} frames closed, {} dropped, {:.1} MiB queued to the writer and {:.1} \
         written, backlog {:.1} MiB, {:.2} copies lost",
        f(at::WATCHED),
        f(at::FULL),
        f(at::COUNTED),
        f(at::COPIES),
        f(at::COPY_BYTES) / f64::from(1 << 20),
        f(at::CAP),
        f(at::ROOM),
        f(at::FROZEN),
        f(at::STATE),
        f(at::KIND),
        f(at::DROPPED),
        f(at::SAME),
        f(at::ASSET),
        f(at::CONSTS),
        f(at::CONSTS_CAP),
        f(at::CONSTS_CUT),
        f(at::CARD),
        f(at::CARD_NONE),
        f(at::RING_BYTES) / f64::from(1 << 20),
        config().map_or(0, |c| c.ring >> 20),
        f(at::PENDING_LOST),
        f(at::ROWS),
        f(at::ROWS_BUSY),
        f32::from_bits(BEST.swap(0, Relaxed)),
        TRIGGERS[0].load(Relaxed),
        TRIGGERS[1].load(Relaxed),
        TRIGGERS[2].load(Relaxed),
        if TOGGLE.load(Relaxed) { "on" } else { "off" },
        f(at::TOGGLE_FRAMES),
        n[at::TOGGLE_DROPPED],
        f(at::QUEUED_BYTES) / f64::from(1 << 20),
        f(at::WRITTEN_BYTES) / f64::from(1 << 20),
        (QUEUED.load(Relaxed) + waiting) as f64 / f64::from(1 << 20),
        f(at::LOST),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_at_reads_frames_and_seconds() {
        assert_eq!(parse_at("3000"), Some(At::Frame(3000)));
        assert_eq!(parse_at(" 90s "), Some(At::Seconds(90.0)));
        assert_eq!(parse_at("1.5s"), Some(At::Seconds(1.5)));
        assert_eq!(parse_at("-2s"), None);
        assert_eq!(parse_at("soon"), None);
        assert_eq!(parse_at(""), None);
    }

    #[test]
    fn record_at_is_due_from_its_frame_or_second_on() {
        assert!(!due(At::Frame(100), 99, 1e9));
        assert!(due(At::Frame(100), 100, 0.0));
        assert!(!due(At::Seconds(90.0), u64::MAX, 89.9));
        assert!(due(At::Seconds(90.0), 0, 90.0));
    }
}
