//! The page's own AV1 player: a node's videos, decoded in WebAssembly for a browser that can't.
//!
//! Every video a node keeps is AV1-in-WebM with Opus audio (node/src/media/video.rs makes nothing
//! else). Chrome and Firefox play that natively everywhere; Safari does only on a chip with an AV1
//! decoder - an A17 Pro or later, an M3 or later - and shows an empty box on every Apple device
//! before those (Curtis, 2026-11-28, a post's video blank in Safari on an M1). So the page carries
//! this: given the file's bytes, it hands back the frames as RGBA pictures for a `<canvas>`, and
//! the audio as Opus packets for whichever audio decoder the browser has (js/softvideo.js).
//!
//! Shaped for one caller across a C ABI: [`Player`] is the safe core, the `av1play_*` functions
//! at the bottom its thin skin for JavaScript - numbers and pointers into the module's memory, no
//! binding generator. The input is hostile (any node's file, a modified client's upload): the
//! demux is strict, decoded sizes are bounded before any allocation that scales with them, and
//! all of it runs inside the page's WebAssembly sandbox besides.
//!
//! Seeking decodes from the start: the clips are short (the ingest caps them) and small (320px on
//! the long side), so re-decoding is quicker than tracking keyframes would be worth.

use std::io::Cursor;
use std::mem::MaybeUninit;
use std::ptr::NonNull;

use rav1d::include::dav1d::data::Dav1dData;
use rav1d::include::dav1d::dav1d::{Dav1dContext, Dav1dSettings};
use rav1d::include::dav1d::picture::Dav1dPicture;
use rav1d::src::lib::{
    dav1d_close, dav1d_data_create, dav1d_data_unref, dav1d_default_settings, dav1d_get_picture,
    dav1d_open, dav1d_picture_unref, dav1d_send_data,
};
use webm_iterable::matroska_spec::{Block, Master, MatroskaSpec, SimpleBlock};
use webm_iterable::WebmIterator;

// ---------------------------------------------------------------------------------------------
// Bounds
// ---------------------------------------------------------------------------------------------

/// The largest side a frame may declare or decode to. The node crushes to 320px; this leaves room
/// for anything it might make later and refuses a bomb.
const MAX_DIMENSION: u32 = 4096;

/// The most packets of either kind one file may hold: an hour at 50 a second, far past anything
/// the ingest lets through, and a bound on the demux's memory.
const MAX_PACKETS: usize = 180_000;

/// The file's largest acceptable size, before any of it is read.
const MAX_INPUT_BYTES: usize = 512 * 1024 * 1024;

// ---------------------------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------------------------

/// One packet from the file: when it starts, in milliseconds from the start, and its bytes.
pub struct Packet {
    pub ms: u64,
    pub data: Vec<u8>,
}

/// The audio track: Opus, as the file carries it.
pub struct Audio {
    /// The `OpusHead` the track declares (RFC 7845 5.1): channels, pre-skip, and the rest. An
    /// audio decoder takes it as its description.
    pub opus_head: Vec<u8>,
    pub packets: Vec<Packet>,
}

/// A demuxed file: one AV1 video track, and at most one Opus audio track.
pub struct Demuxed {
    pub width: u32,
    pub height: u32,
    /// The length the file declares, when it does.
    pub declared_ms: Option<u64>,
    pub video: Vec<Packet>,
    pub audio: Option<Audio>,
}

/// A decoded frame, ready for a canvas: `width * height * 4` bytes of opaque RGBA.
pub struct Frame {
    pub ms: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// A video, opened: its packets, and a decoder positioned somewhere in them.
pub struct Player {
    pub demuxed: Demuxed,
    decoder: Decoder,
    /// The next video packet to send.
    next_packet: usize,
    /// How many pictures have come out since the start: picture `i` shows at packet `i`'s time.
    pictures_out: usize,
    /// The last frame [`Player::next_frame`] made, which JavaScript reads out of memory.
    pub frame: Option<Frame>,
}

// ---------------------------------------------------------------------------------------------
// Demux
// ---------------------------------------------------------------------------------------------

/// Read a WebM into its packets: exactly one video track, AV1; at most one audio track, Opus with
/// its `OpusHead`; anything else refused. The same closed set the node's ingest accepts.
pub fn demux(input: &[u8]) -> Result<Demuxed, String> {
    if input.len() > MAX_INPUT_BYTES {
        return Err(format!("{} bytes is over the player's bound", input.len()));
    }
    let mut source = Cursor::new(input);
    // Track entries arrive whole, so each one's children can be read together.
    let tags = WebmIterator::new(&mut source, &[MatroskaSpec::TrackEntry(Master::Start)]);

    let mut timestamp_scale: u64 = 1_000_000; // Matroska's default: ticks of a millisecond
    let mut declared_ms = None;
    let mut cluster_ticks: u64 = 0;
    let mut video_track = None;
    let mut audio_track = None;
    let mut width = 0;
    let mut height = 0;
    let mut opus_head = None;
    let mut video = Vec::new();
    let mut audio = Vec::new();

    for tag in tags {
        let tag = tag.map_err(|e| format!("not a WebM this player reads: {e}"))?;
        match tag {
            MatroskaSpec::TimestampScale(scale) => timestamp_scale = scale.max(1),
            MatroskaSpec::Duration(ticks) => {
                let ms = ticks * timestamp_scale as f64 / 1_000_000.0;
                if ms.is_finite() && ms >= 0.0 {
                    declared_ms = Some(ms as u64);
                }
            }
            MatroskaSpec::TrackEntry(Master::Full(children)) => {
                let number = find_uint(&children, |t| matches!(t, MatroskaSpec::TrackNumber(_)))
                    .ok_or("a track without a number")?;
                let kind = find_uint(&children, |t| matches!(t, MatroskaSpec::TrackType(_)));
                let codec = children
                    .iter()
                    .find_map(|t| match t {
                        MatroskaSpec::CodecID(id) => Some(id.as_str()),
                        _ => None,
                    })
                    .unwrap_or("");
                match (kind, codec) {
                    (Some(1), "V_AV1") if video_track.is_none() => {
                        let (w, h) = dimensions(&children).ok_or("a video track without a size")?;
                        if w == 0 || h == 0 || w > MAX_DIMENSION || h > MAX_DIMENSION {
                            return Err(format!("a video of {w}x{h}"));
                        }
                        width = w;
                        height = h;
                        video_track = Some(number);
                    }
                    (Some(2), "A_OPUS") if audio_track.is_none() => {
                        let head = children
                            .iter()
                            .find_map(|t| match t {
                                MatroskaSpec::CodecPrivate(data) => Some(data.clone()),
                                _ => None,
                            })
                            .ok_or("an Opus track without its OpusHead")?;
                        if head.len() < 19 || &head[..8] != b"OpusHead" {
                            return Err("an Opus track whose OpusHead isn't one".into());
                        }
                        opus_head = Some(head);
                        audio_track = Some(number);
                    }
                    _ => return Err(format!("a track this player doesn't play ({codec:?})")),
                }
            }
            MatroskaSpec::Timestamp(ticks) => cluster_ticks = ticks,
            MatroskaSpec::SimpleBlock(ref data) => {
                let block = SimpleBlock::try_from(data.as_slice())
                    .map_err(|e| format!("a damaged block: {e}"))?;
                let frames =
                    block.read_frame_data().map_err(|e| format!("a damaged block: {e}"))?;
                let ms = block_ms(cluster_ticks, block.timestamp, timestamp_scale);
                for frame in &frames {
                    file_packet(
                        block.track,
                        ms,
                        frame.data,
                        video_track,
                        audio_track,
                        &mut video,
                        &mut audio,
                    )?;
                }
            }
            MatroskaSpec::Block(ref data) => {
                let block = Block::try_from(data.as_slice())
                    .map_err(|e| format!("a damaged block: {e}"))?;
                let frames =
                    block.read_frame_data().map_err(|e| format!("a damaged block: {e}"))?;
                let ms = block_ms(cluster_ticks, block.timestamp, timestamp_scale);
                for frame in &frames {
                    file_packet(
                        block.track,
                        ms,
                        frame.data,
                        video_track,
                        audio_track,
                        &mut video,
                        &mut audio,
                    )?;
                }
            }
            _ => {}
        }
    }

    if video_track.is_none() || video.is_empty() {
        return Err("no AV1 video in it".into());
    }
    let audio = opus_head.map(|opus_head| Audio { opus_head, packets: audio });
    Ok(Demuxed { width, height, declared_ms, video, audio })
}

/// A block's start, in milliseconds: its cluster's time plus its own offset, in the file's ticks.
fn block_ms(cluster_ticks: u64, offset_ticks: i16, timestamp_scale: u64) -> u64 {
    let ticks = cluster_ticks.saturating_add_signed(i64::from(offset_ticks));
    ticks.saturating_mul(timestamp_scale) / 1_000_000
}

/// Put one of a block's frames in its track's list; a block for no track we kept is noise.
fn file_packet(
    track: u64,
    ms: u64,
    data: &[u8],
    video_track: Option<u64>,
    audio_track: Option<u64>,
    video: &mut Vec<Packet>,
    audio: &mut Vec<Packet>,
) -> Result<(), String> {
    let list = if Some(track) == video_track {
        video
    } else if Some(track) == audio_track {
        audio
    } else {
        return Ok(());
    };
    if list.len() >= MAX_PACKETS {
        return Err("more packets than this player keeps".into());
    }
    list.push(Packet { ms, data: data.to_vec() });
    Ok(())
}

fn find_uint(children: &[MatroskaSpec], pick: impl Fn(&MatroskaSpec) -> bool) -> Option<u64> {
    use webm_iterable::matroska_spec::EbmlTag;
    children.iter().find(|t| pick(t)).and_then(|t| t.as_unsigned_int().copied())
}

fn dimensions(children: &[MatroskaSpec]) -> Option<(u32, u32)> {
    let video = children.iter().find_map(|t| match t {
        MatroskaSpec::Video(Master::Full(v)) => Some(v),
        _ => None,
    })?;
    let w = find_uint(video, |t| matches!(t, MatroskaSpec::PixelWidth(_)))?;
    let h = find_uint(video, |t| matches!(t, MatroskaSpec::PixelHeight(_)))?;
    Some((u32::try_from(w).ok()?, u32::try_from(h).ok()?))
}

// ---------------------------------------------------------------------------------------------
// Playing
// ---------------------------------------------------------------------------------------------

impl Player {
    /// Open a file: demux it whole and stand a decoder at its start.
    pub fn open(input: &[u8]) -> Result<Player, String> {
        let demuxed = demux(input)?;
        Ok(Player {
            demuxed,
            decoder: Decoder::open()?,
            next_packet: 0,
            pictures_out: 0,
            frame: None,
        })
    }

    /// Decode the next frame into [`Player::frame`]: `Ok(true)` with one there, `Ok(false)` at the
    /// end. `convert` false skips the colour conversion - a seek's frames are never shown.
    pub fn next_frame(&mut self, convert: bool) -> Result<bool, String> {
        loop {
            if let Some(picture) = self.decoder.take_picture()? {
                self.emit(picture, convert);
                return Ok(true);
            }
            let Some(packet) = self.demuxed.video.get(self.next_packet) else {
                // The end of the packets: whatever the decoder still holds comes out now.
                return match self.decoder.drain()? {
                    Some(picture) => {
                        self.emit(picture, convert);
                        Ok(true)
                    }
                    None => Ok(false),
                };
            };
            self.next_packet += 1;
            self.decoder.send(&packet.data)?;
        }
    }

    /// Start again from the first frame (a fresh decoder: AV1 can't step backwards).
    pub fn rewind(&mut self) -> Result<(), String> {
        self.decoder = Decoder::open()?;
        self.next_packet = 0;
        self.pictures_out = 0;
        self.frame = None;
        Ok(())
    }

    /// Stand at `ms`: decode from the start, unconverted, to the last frame at or before it, and
    /// convert that one. `Ok(false)` if the video has no frame there (past its end).
    pub fn seek(&mut self, ms: u64) -> Result<bool, String> {
        self.rewind()?;
        let video = &self.demuxed.video;
        // The last frame that starts at or before `ms` (the first, if `ms` is before them all).
        let target = video.iter().rposition(|p| p.ms <= ms).unwrap_or(0);
        while self.pictures_out < target {
            if !self.next_frame(false)? {
                return Ok(false);
            }
        }
        self.next_frame(true)
    }

    fn emit(&mut self, picture: Picture, convert: bool) {
        let index = self.pictures_out.min(self.demuxed.video.len() - 1);
        self.pictures_out += 1;
        let ms = self.demuxed.video[index].ms;
        let rgba = if convert { picture.to_rgba() } else { Vec::new() };
        self.frame = Some(Frame { ms, width: picture.width, height: picture.height, rgba });
    }
}

// ---------------------------------------------------------------------------------------------
// The decoder: rav1d glue, and the only unsafe code here
// ---------------------------------------------------------------------------------------------

/// A decoded picture's planes, copied out of rav1d (stride padding removed) before rav1d's own
/// memory goes. `layout` is dav1d's: 0 monochrome, 1 4:2:0, 2 4:2:2, 3 4:4:4.
struct Picture {
    width: u32,
    height: u32,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    chroma_width: usize,
    layout: u32,
    matrix: u32,
    full_range: bool,
}

/// A live rav1d context, closed on drop. Single-threaded with one frame of delay: there are no
/// threads in the page's WebAssembly, and a player wants each picture as soon as it can have it.
struct Decoder {
    context: Option<Dav1dContext>,
}

impl Decoder {
    fn open() -> Result<Decoder, String> {
        // SAFETY: `settings` is fully written by `dav1d_default_settings` before it's read, and
        // `dav1d_open` writes `context` before anything uses it.
        unsafe {
            let mut settings = MaybeUninit::<Dav1dSettings>::uninit();
            dav1d_default_settings(NonNull::new(settings.as_mut_ptr()).expect("a local"));
            let mut settings = settings.assume_init();
            settings.n_threads = 1;
            settings.max_frame_delay = 1;
            let mut context: Option<Dav1dContext> = None;
            if dav1d_open(NonNull::new(&mut context), NonNull::new(&mut settings)).0 != 0
                || context.is_none()
            {
                return Err("the AV1 decoder wouldn't open".into());
            }
            Ok(Decoder { context })
        }
    }

    /// Hand the decoder one packet (a temporal unit), whole. With one frame of delay it takes a
    /// packet only once the picture before it is collected, which [`Player::next_frame`] does
    /// before sending another; a packet it still refuses is a broken stream.
    fn send(&mut self, packet: &[u8]) -> Result<(), String> {
        if packet.is_empty() {
            return Err("an empty AV1 packet".into());
        }
        // SAFETY: `data` is fully set up by `dav1d_data_create` (checked) before use, and released
        // on every path; every pointer handed over points at a live local.
        unsafe {
            let mut data = MaybeUninit::<Dav1dData>::uninit();
            let destination = dav1d_data_create(NonNull::new(data.as_mut_ptr()), packet.len());
            if destination.is_null() {
                return Err("the AV1 decoder wouldn't take a packet".into());
            }
            let mut data = data.assume_init();
            std::ptr::copy_nonoverlapping(packet.as_ptr(), destination, packet.len());
            let sent = dav1d_send_data(self.context, NonNull::new(&mut data));
            let left = data.sz;
            dav1d_data_unref(NonNull::new(&mut data));
            // A refusal with the whole packet left is "collect a picture first"; Player never
            // sends with one waiting, so here it means the stream is broken. A partial take is
            // fine: the rest is in the decoder's own queue.
            if sent.0 != 0 && left == packet.len() {
                return Err(format!("the AV1 decoder refused a packet ({})", sent.0));
            }
        }
        Ok(())
    }

    /// The next picture, if one is ready.
    fn take_picture(&mut self) -> Result<Option<Picture>, String> {
        // SAFETY: the context is live (closed only on drop). A zeroed picture is a valid empty
        // one, which `dav1d_get_picture` overwrites whole on success; it is released after its
        // planes are copied out, on every path.
        unsafe {
            let mut picture = MaybeUninit::<Dav1dPicture>::zeroed().assume_init();
            if dav1d_get_picture(self.context, NonNull::new(&mut picture)).0 != 0 {
                return Ok(None);
            }
            let copied = copy_picture(&picture);
            dav1d_picture_unref(NonNull::new(&mut picture));
            copied.map(Some)
        }
    }

    /// At the end of the packets: the picture the delay still holds, if any.
    fn drain(&mut self) -> Result<Option<Picture>, String> {
        self.take_picture()
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: the context came from `dav1d_open` and is closed here only, once.
        unsafe { dav1d_close(NonNull::new(&mut self.context)) }
    }
}

/// Copy a decoded picture's planes out of rav1d, checking its real size against the bounds (the
/// track only claimed one).
///
/// # Safety
/// `picture` must be one `dav1d_get_picture` filled, not yet released.
unsafe fn copy_picture(picture: &Dav1dPicture) -> Result<Picture, String> {
    let width = picture.p.w as usize;
    let height = picture.p.h as usize;
    if picture.p.bpc != 8 {
        return Err(format!("{}-bit video", picture.p.bpc));
    }
    if width == 0
        || height == 0
        || width > MAX_DIMENSION as usize
        || height > MAX_DIMENSION as usize
    {
        return Err(format!("a frame of {width}x{height}"));
    }
    let layout = picture.p.layout;
    let (chroma_width, chroma_height) = match layout {
        1 => (width.div_ceil(2), height.div_ceil(2)),
        2 => (width.div_ceil(2), height),
        3 => (width, height),
        _ => (0, 0),
    };
    let plane = |index: usize| {
        picture.data[index]
            .map(|p| p.as_ptr() as *const u8)
            .ok_or_else(|| format!("a frame missing plane {index}"))
    };
    // SAFETY (each copy): rav1d's plane `i` holds rows `stride` bytes apart, each at least the
    // plane's width; plane 0 is luma, 1 and 2 chroma sharing `stride[1]`.
    let y = unsafe { copy_plane(plane(0)?, picture.stride[0], width, height) };
    let (u, v) = if layout == 0 {
        (Vec::new(), Vec::new())
    } else {
        unsafe {
            (
                copy_plane(plane(1)?, picture.stride[1], chroma_width, chroma_height),
                copy_plane(plane(2)?, picture.stride[1], chroma_width, chroma_height),
            )
        }
    };
    let (matrix, full_range) = match picture.seq_hdr {
        // SAFETY: a live picture's sequence header is live.
        Some(header) => {
            let header = unsafe { header.as_ref() };
            (header.mtrx, header.color_range != 0)
        }
        None => (6, false), // BT.601, limited: what web encoders, ours included, say
    };
    Ok(Picture {
        width: width as u32,
        height: height as u32,
        y,
        u,
        v,
        chroma_width,
        layout,
        matrix,
        full_range,
    })
}

/// # Safety
/// `base` must start `height` rows spaced `stride` bytes apart, each with `width` readable bytes.
unsafe fn copy_plane(base: *const u8, stride: isize, width: usize, height: usize) -> Vec<u8> {
    let mut out = vec![0u8; width * height];
    for row in 0..height {
        // SAFETY: the caller's contract.
        unsafe {
            std::ptr::copy_nonoverlapping(
                base.offset(row as isize * stride),
                out.as_mut_ptr().add(row * width),
                width,
            );
        }
    }
    out
}

impl Picture {
    /// The picture as opaque RGBA, chroma upsampled by nearest neighbour - the node's own
    /// conversion (video.rs `decoded_to_rgba`), in integer arithmetic for a phone's sake.
    fn to_rgba(&self) -> Vec<u8> {
        let (w, h) = (self.width as usize, self.height as usize);
        let mut out = vec![255u8; w * h * 4];
        let (shift_x, shift_y) = match self.layout {
            1 => (1, 1),
            2 => (1, 0),
            _ => (0, 0),
        };
        // Luma weights by the AV1 matrix code (ITU-T H.273); anything unlisted is BT.601.
        let (kr, kb) = match self.matrix {
            1 => (0.2126, 0.0722),
            4 => (0.30, 0.11),
            7 => (0.212, 0.087),
            _ => (0.299, 0.114),
        };
        let identity = self.matrix == 0;
        // The YCbCr -> RGB matrix in 16.16 fixed point, with the studio-swing expansion folded in.
        let (y_gain, c_gain, y_offset) =
            if self.full_range { (1.0, 1.0, 0.0) } else { (255.0 / 219.0, 255.0 / 224.0, 16.0) };
        let kg = 1.0 - kr - kb;
        let fixed = |x: f64| (x * 65536.0).round() as i32;
        let y_mul = fixed(y_gain);
        let r_cr = fixed(2.0 * (1.0 - kr) * c_gain);
        let b_cb = fixed(2.0 * (1.0 - kb) * c_gain);
        let g_cr = fixed(2.0 * (1.0 - kr) * kr / kg * c_gain);
        let g_cb = fixed(2.0 * (1.0 - kb) * kb / kg * c_gain);
        let y_offset = y_offset as i32;
        let clamp = |x: i32| ((x + 32768) >> 16).clamp(0, 255) as u8;
        for row in 0..h {
            let chroma_row = (row >> shift_y) * self.chroma_width;
            for col in 0..w {
                let luma = i32::from(self.y[row * w + col]);
                let at = (row * w + col) * 4;
                if self.layout == 0 {
                    let grey = clamp((luma - y_offset) * y_mul);
                    out[at..at + 3].copy_from_slice(&[grey, grey, grey]);
                    continue;
                }
                let c = chroma_row + (col >> shift_x);
                let (cb, cr) = (i32::from(self.u[c]), i32::from(self.v[c]));
                if identity {
                    // The planes carry G, B, R directly.
                    out[at..at + 3].copy_from_slice(&[cr as u8, luma as u8, cb as u8]);
                    continue;
                }
                let y = (luma - y_offset) * y_mul;
                let (cb, cr) = (cb - 128, cr - 128);
                out[at] = clamp(y + r_cr * cr);
                out[at + 1] = clamp(y - g_cr * cr - g_cb * cb);
                out[at + 2] = clamp(y + b_cb * cb);
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------------------------
// The C ABI: what js/softvideo.js calls
// ---------------------------------------------------------------------------------------------
//
// Pointers are offsets into the module's memory; a player is a `Box<Player>` handed out as one and
// taken back by `av1play_close`. The calls that can fail return a negative number, and the reason
// sits in `av1play_error` until the next call. Each export is `unsafe` only in that JavaScript must
// pass back what it was given.

thread_local! {
    static LAST_ERROR: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

fn fail(reason: String) -> i32 {
    LAST_ERROR.with(|e| *e.borrow_mut() = reason);
    -1
}

/// Room for `len` bytes, for JavaScript to fill (and give back with [`av1play_free`]).
#[no_mangle]
pub extern "C" fn av1play_alloc(len: usize) -> *mut u8 {
    let mut buffer = vec![0u8; len].into_boxed_slice();
    let pointer = buffer.as_mut_ptr();
    std::mem::forget(buffer);
    pointer
}

/// # Safety
/// `pointer` and `len` must be a pair [`av1play_alloc`] gave out, freed once.
#[no_mangle]
pub unsafe extern "C" fn av1play_free(pointer: *mut u8, len: usize) {
    if !pointer.is_null() {
        // SAFETY: the caller's contract: this is av1play_alloc's boxed slice, whole.
        drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(pointer, len)) });
    }
}

/// Open a file from `len` bytes at `bytes` (copied: free them after). Null on failure.
///
/// # Safety
/// `bytes` must point at `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn av1play_open(bytes: *const u8, len: usize) -> *mut Player {
    // SAFETY: the caller's contract.
    let input = unsafe { std::slice::from_raw_parts(bytes, len) };
    match Player::open(input) {
        Ok(player) => Box::into_raw(Box::new(player)),
        Err(reason) => {
            fail(reason);
            std::ptr::null_mut()
        }
    }
}

/// # Safety
/// `player` must be one [`av1play_open`] gave out, closed once.
#[no_mangle]
pub unsafe extern "C" fn av1play_close(player: *mut Player) {
    if !player.is_null() {
        // SAFETY: the caller's contract.
        drop(unsafe { Box::from_raw(player) });
    }
}

/// The reason the last failing call gave, as UTF-8: its pointer (length from
/// [`av1play_error_len`]). Valid until the next call.
#[no_mangle]
pub extern "C" fn av1play_error() -> *const u8 {
    LAST_ERROR.with(|e| e.borrow().as_ptr())
}

#[no_mangle]
pub extern "C" fn av1play_error_len() -> usize {
    LAST_ERROR.with(|e| e.borrow().len())
}

/// The video's size, as its track declares it.
///
/// # Safety
/// `player` must be live: from [`av1play_open`], not yet closed.
#[no_mangle]
pub unsafe extern "C" fn av1play_width(player: *const Player) -> u32 {
    unsafe { &*player }.demuxed.width
}

/// # Safety
/// `player` must be live: from [`av1play_open`], not yet closed.
#[no_mangle]
pub unsafe extern "C" fn av1play_height(player: *const Player) -> u32 {
    unsafe { &*player }.demuxed.height
}

/// The video's length in milliseconds: the last frame's start plus one frame's spacing, or the
/// declared length if that's longer (the audio may run past the last frame).
///
/// # Safety
/// `player` must be live: from [`av1play_open`], not yet closed.
#[no_mangle]
pub unsafe extern "C" fn av1play_duration_ms(player: *const Player) -> f64 {
    let demuxed = &unsafe { &*player }.demuxed;
    let video = &demuxed.video;
    let last = video.last().map_or(0, |p| p.ms);
    let spacing =
        if video.len() > 1 { (last - video[0].ms) / (video.len() as u64 - 1) } else { 50 };
    (last + spacing).max(demuxed.declared_ms.unwrap_or(0)) as f64
}

/// Decode the next frame: 1 with one ready to read, 0 at the end, -1 on failure.
///
/// # Safety
/// `player` must be live: from [`av1play_open`], not yet closed.
#[no_mangle]
pub unsafe extern "C" fn av1play_next_frame(player: *mut Player) -> i32 {
    match unsafe { &mut *player }.next_frame(true) {
        Ok(true) => 1,
        Ok(false) => 0,
        Err(reason) => fail(reason),
    }
}

/// Stand at `ms` (see [`Player::seek`]): 1 with that frame ready to read, 0 past the end, -1 on
/// failure.
///
/// # Safety
/// `player` must be live: from [`av1play_open`], not yet closed.
#[no_mangle]
pub unsafe extern "C" fn av1play_seek(player: *mut Player, ms: f64) -> i32 {
    match unsafe { &mut *player }.seek(ms.max(0.0) as u64) {
        Ok(true) => 1,
        Ok(false) => 0,
        Err(reason) => fail(reason),
    }
}

/// The frame last decoded: its RGBA bytes' pointer (`width * height * 4` of them), its size and
/// its time. Valid until the next decoding call.
///
/// # Safety
/// `player` must be live: from [`av1play_open`], not yet closed.
#[no_mangle]
pub unsafe extern "C" fn av1play_frame_rgba(player: *const Player) -> *const u8 {
    unsafe { &*player }.frame.as_ref().map_or(std::ptr::null(), |f| f.rgba.as_ptr())
}

/// # Safety
/// `player` must be live: from [`av1play_open`], not yet closed.
#[no_mangle]
pub unsafe extern "C" fn av1play_frame_width(player: *const Player) -> u32 {
    unsafe { &*player }.frame.as_ref().map_or(0, |f| f.width)
}

/// # Safety
/// `player` must be live: from [`av1play_open`], not yet closed.
#[no_mangle]
pub unsafe extern "C" fn av1play_frame_height(player: *const Player) -> u32 {
    unsafe { &*player }.frame.as_ref().map_or(0, |f| f.height)
}

/// # Safety
/// `player` must be live: from [`av1play_open`], not yet closed.
#[no_mangle]
pub unsafe extern "C" fn av1play_frame_ms(player: *const Player) -> f64 {
    unsafe { &*player }.frame.as_ref().map_or(0.0, |f| f.ms as f64)
}

/// How many Opus packets the audio track has: 0 for a silent video.
///
/// # Safety
/// `player` must be live: from [`av1play_open`], not yet closed.
#[no_mangle]
pub unsafe extern "C" fn av1play_audio_count(player: *const Player) -> usize {
    unsafe { &*player }.demuxed.audio.as_ref().map_or(0, |a| a.packets.len())
}

/// The audio track's `OpusHead`: pointer, and length from [`av1play_opus_head_len`].
///
/// # Safety
/// `player` must be live: from [`av1play_open`], not yet closed.
#[no_mangle]
pub unsafe extern "C" fn av1play_opus_head(player: *const Player) -> *const u8 {
    unsafe { &*player }.demuxed.audio.as_ref().map_or(std::ptr::null(), |a| a.opus_head.as_ptr())
}

/// # Safety
/// `player` must be live: from [`av1play_open`], not yet closed.
#[no_mangle]
pub unsafe extern "C" fn av1play_opus_head_len(player: *const Player) -> usize {
    unsafe { &*player }.demuxed.audio.as_ref().map_or(0, |a| a.opus_head.len())
}

/// Audio packet `index`: its bytes' pointer, length and start. `index` must be under
/// [`av1play_audio_count`].
///
/// # Safety
/// `player` must be live: from [`av1play_open`], not yet closed.
#[no_mangle]
pub unsafe extern "C" fn av1play_audio_packet(player: *const Player, index: usize) -> *const u8 {
    audio_packet(player, index).map_or(std::ptr::null(), |p| p.data.as_ptr())
}

/// # Safety
/// `player` must be live: from [`av1play_open`], not yet closed.
#[no_mangle]
pub unsafe extern "C" fn av1play_audio_packet_len(player: *const Player, index: usize) -> usize {
    audio_packet(player, index).map_or(0, |p| p.data.len())
}

/// # Safety
/// `player` must be live: from [`av1play_open`], not yet closed.
#[no_mangle]
pub unsafe extern "C" fn av1play_audio_packet_ms(player: *const Player, index: usize) -> f64 {
    audio_packet(player, index).map_or(0.0, |p| p.ms as f64)
}

fn audio_packet<'a>(player: *const Player, index: usize) -> Option<&'a Packet> {
    // SAFETY: every caller is an export whose contract makes `player` live.
    unsafe { &*player }.demuxed.audio.as_ref().and_then(|a| a.packets.get(index))
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// A file the node's own crush made (node/src/media/video.rs, from the Chrome intermediary in
    /// sample_media): the shape every video a node serves has.
    fn crushed() -> Vec<u8> {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../sample_media/crushed_av1_opus.webm");
        std::fs::read(path).unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    #[test]
    fn it_plays_a_crushed_video_through() {
        let mut player = Player::open(&crushed()).expect("opens");
        let (w, h) = (player.demuxed.width, player.demuxed.height);
        assert!(w > 0 && h > 0 && w.max(h) <= 320, "{w}x{h}");
        let packets = player.demuxed.video.len();
        let mut frames = 0;
        let mut last_ms = None;
        while player.next_frame(true).expect("decodes") {
            let frame = player.frame.as_ref().expect("a frame");
            assert_eq!((frame.width, frame.height), (w, h));
            assert_eq!(frame.rgba.len(), (w * h * 4) as usize);
            assert!(last_ms.is_none_or(|last| frame.ms >= last), "time runs forward");
            last_ms = Some(frame.ms);
            frames += 1;
        }
        assert_eq!(frames, packets, "one frame per packet");
    }

    #[test]
    fn its_frames_are_pictures_not_noise() {
        let mut player = Player::open(&crushed()).expect("opens");
        assert!(player.next_frame(true).expect("decodes"));
        let rgba = &player.frame.as_ref().expect("a frame").rgba;
        // Opaque, and not one flat colour: the conversion found a picture.
        assert!(rgba.chunks(4).all(|p| p[3] == 255));
        let first = &rgba[..3];
        assert!(rgba.chunks(4).any(|p| &p[..3] != first), "more than one colour");
    }

    #[test]
    fn it_keeps_the_sound_as_opus() {
        let player = Player::open(&crushed()).expect("opens");
        let audio = player.demuxed.audio.as_ref().expect("the fixture has sound");
        assert_eq!(&audio.opus_head[..8], b"OpusHead");
        assert!(!audio.packets.is_empty());
    }

    #[test]
    fn seeking_lands_on_the_frame_at_that_time() {
        let mut player = Player::open(&crushed()).expect("opens");
        let middle = player.demuxed.video[player.demuxed.video.len() / 2].ms;
        assert!(player.seek(middle).expect("seeks"));
        let frame = player.frame.as_ref().expect("a frame");
        assert_eq!(frame.ms, middle);
        assert!(!frame.rgba.is_empty(), "the frame landed on is converted");
        // And back to the start.
        assert!(player.seek(0).expect("seeks"));
        assert_eq!(player.frame.as_ref().expect("a frame").ms, player.demuxed.video[0].ms);
    }

    #[test]
    fn it_refuses_what_isnt_a_webm() {
        assert!(Player::open(b"not a video at all").is_err());
        assert!(Player::open(&[]).is_err());
    }

    #[test]
    fn a_truncated_file_fails_or_plays_short_but_never_panics() {
        let whole = crushed();
        for cut in [64, 200, whole.len() / 3, whole.len() / 2] {
            if let Ok(mut player) = Player::open(&whole[..cut]) {
                while let Ok(true) = player.next_frame(true) {}
            }
        }
    }

    #[test]
    fn the_c_skin_opens_reads_and_closes() {
        let input = crushed();
        unsafe {
            let player = av1play_open(input.as_ptr(), input.len());
            assert!(!player.is_null());
            assert!(av1play_duration_ms(player) > 0.0);
            assert_eq!(av1play_next_frame(player), 1);
            assert!(!av1play_frame_rgba(player).is_null());
            assert_eq!(av1play_frame_width(player), av1play_width(player));
            av1play_close(player);
            assert!(av1play_open(b"nope".as_ptr(), 4).is_null());
            assert!(av1play_error_len() > 0);
        }
    }
}
