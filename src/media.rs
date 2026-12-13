//! Everything video-related, done in-process with the statically linked FFmpeg libraries.
//! Nothing here writes any file except the output video the user chose.

use ffmpeg_next as ff;
use ff::format::Pixel;
use ff::software::{resampling, scaling};
use ff::util::format::sample::{Sample, Type as SampleType};
use ff::{codec, decoder, encoder, format, frame, media, picture, ChannelLayout, Dictionary, Packet, Rational};
use crate::tonemap::{hdr420p10_to_sdr420, hdr_kind, tonemap, Dst420, Hdr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub const CANCELLED: &str = "\u{0}cancelled";

pub fn init() {
    let _ = ff::init();
    ff::util::log::set_level(ff::util::log::Level::Quiet);
}

fn q2f(r: Rational) -> f64 {
    if r.denominator() == 0 {
        0.0
    } else {
        r.numerator() as f64 / r.denominator() as f64
    }
}

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// FFmpeg readers that turn text files (.nfo, .diz, .ans, .txt, ...) into a scrolling
/// "video" of the text. Such files are not videos.
const TEXT_FORMATS: [&str; 5] = ["tty", "bin", "xbin", "adf", "idf"];

fn is_text_art(id: codec::Id) -> bool {
    matches!(id, codec::Id::ANSI | codec::Id::BINTEXT | codec::Id::XBIN | codec::Id::IDF)
}

fn best_video(ictx: &format::context::Input) -> Option<usize> {
    let ok = |s: &format::stream::Stream| {
        s.parameters().medium() == media::Type::Video
            && !s.disposition().contains(format::stream::Disposition::ATTACHED_PIC)
            && !is_text_art(s.parameters().id())
    };
    if let Some(s) = ictx.streams().best(media::Type::Video) {
        if ok(&s) {
            return Some(s.index());
        }
    }
    ictx.streams().find(|s| ok(s)).map(|s| s.index())
}

fn best_audio(ictx: &format::context::Input) -> Option<usize> {
    ictx.streams().best(media::Type::Audio).map(|s| s.index())
}

/// The audio stream the user picked, if it really is an audio stream of this file.
fn chosen_audio(ictx: &format::context::Input, idx: Option<usize>) -> Option<usize> {
    let i = idx?;
    let st = ictx.stream(i)?;
    (st.parameters().medium() == media::Type::Audio).then_some(i)
}

/// Language and name of a track, carried over to the saved file.
fn track_metadata(st: &format::stream::Stream) -> Dictionary<'static> {
    let mut d = Dictionary::new();
    for key in ["language", "title"] {
        if let Some(v) = st.metadata().get(key) {
            d.set(key, v);
        }
    }
    d
}

fn channels_of(st: &format::stream::Stream) -> u32 {
    unsafe { (*st.parameters().as_ptr()).ch_layout.nb_channels.max(0) as u32 }
}

/// Human description of an audio stream, e.g. "eng · AAC 5.1 · Director's commentary".
fn describe_audio(st: &format::stream::Stream) -> String {
    let meta = st.metadata();
    let mut parts: Vec<String> = Vec::new();
    if let Some(lang) = meta.get("language").filter(|l| !l.is_empty() && *l != "und") {
        parts.push(lang.to_string());
    }
    let codec = st.parameters().id().name().to_uppercase();
    let ch = match channels_of(st) {
        0 => String::new(),
        1 => "mono".into(),
        2 => "stereo".into(),
        6 => "5.1".into(),
        8 => "7.1".into(),
        n => format!("{n} ch"),
    };
    parts.push(format!("{codec} {ch}").trim().to_string());
    if let Some(title) = meta.get("title").or_else(|| meta.get("handler_name")).filter(|t| {
        let t = t.trim();
        !t.is_empty() && !t.eq_ignore_ascii_case("SoundHandler") && !t.eq_ignore_ascii_case("Sound Media Handler")
    }) {
        parts.push(title.trim().to_string());
    }
    parts.join(" · ")
}

fn stream_fps(st: &format::stream::Stream) -> (f64, Rational) {
    for r in [st.avg_frame_rate(), st.rate()] {
        let f = q2f(r);
        if f > 0.5 && f < 500.0 {
            return (f, r);
        }
    }
    (25.0, Rational(25, 1))
}

/// Scaler that turns an HDR frame into RGB48 (still HDR-encoded, BT.2020) for tone mapping.
fn hdr_scaler(f: &frame::Video, dw: u32, dh: u32, flags: scaling::Flags) -> Result<scaling::Context, ff::Error> {
    let mut ctx = scaling::Context::get(f.format(), f.width(), f.height(), Pixel::RGB48LE, dw, dh, flags)?;
    unsafe {
        let coef = ff::ffi::sws_getCoefficients(ff::ffi::SWS_CS_BT2020 as i32);
        let full = (f.color_range() == ff::color::Range::JPEG) as i32;
        ff::ffi::sws_setColorspaceDetails(ctx.as_mut_ptr(), coef, full, coef, 1, 0, 1 << 16, 1 << 16);
    }
    Ok(ctx)
}

fn threaded(ctx: &mut codec::context::Context) {
    ctx.set_threading(codec::threading::Config { kind: codec::threading::Type::Frame, count: 0 });
}

// --------------------------------------------------------------------------
//  Probe
// --------------------------------------------------------------------------
#[derive(Clone, Debug)]
pub struct MediaInfo {
    pub path: PathBuf,
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub has_video: bool,
    pub has_audio: bool,
    /// All audio tracks of the file, in file order.
    pub audio_tracks: Vec<AudioTrack>,
    /// Stream index of the track FFmpeg considers the main one.
    pub default_audio: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct AudioTrack {
    /// stream index in the file
    pub index: usize,
    /// e.g. "eng · AAC 5.1 · Commentary"
    pub label: String,
}

pub fn probe(path: &Path) -> Result<MediaInfo, String> {
    let ictx = format::input(&path).map_err(err)?;
    if TEXT_FORMATS.contains(&ictx.format().name()) {
        return Err("this is a text file, not a video".into());
    }
    let mut duration = if ictx.duration() > 0 { ictx.duration() as f64 / 1_000_000.0 } else { 0.0 };
    let vi = best_video(&ictx);
    let ai = best_audio(&ictx);
    let (mut width, mut height, mut fps) = (0, 0, 25.0);
    if let Some(i) = vi {
        let st = ictx.stream(i).unwrap();
        fps = stream_fps(&st).0;
        if let Ok(ctx) = codec::context::Context::from_parameters(st.parameters()) {
            if let Ok(dec) = ctx.decoder().video() {
                width = dec.width();
                height = dec.height();
            }
        }
        if duration <= 0.0 && st.duration() > 0 {
            duration = st.duration() as f64 * q2f(st.time_base());
        }
    }
    if vi.is_none() && ai.is_none() {
        return Err("no video or audio stream".into());
    }
    if duration <= 0.0 {
        return Err("unknown duration".into());
    }
    let audio_tracks: Vec<AudioTrack> = ictx
        .streams()
        .filter(|s| s.parameters().medium() == media::Type::Audio)
        .map(|s| AudioTrack { index: s.index(), label: describe_audio(&s) })
        .collect();
    Ok(MediaInfo {
        path: path.to_path_buf(),
        duration,
        width,
        height,
        fps,
        has_video: vi.is_some(),
        has_audio: ai.is_some(),
        audio_tracks,
        default_audio: ai,
    })
}

// --------------------------------------------------------------------------
//  Preview / playback decoding
// --------------------------------------------------------------------------
pub struct RgbaImage {
    pub w: usize,
    pub h: usize,
    pub data: Vec<u8>,
}

pub struct VideoReader {
    ictx: format::context::Input,
    idx: usize,
    dec: decoder::Video,
    tb: f64,
    pub fps: f64,
    eof_sent: bool,
    scaler: Option<(scaling::Context, (Pixel, u32, u32, u32, u32, Option<Hdr>))>,
}

impl VideoReader {
    pub fn open(path: &Path) -> Result<Self, String> {
        let ictx = format::input(&path).map_err(err)?;
        let idx = best_video(&ictx).ok_or("no video")?;
        let (dec, tb, fps) = {
            let st = ictx.stream(idx).unwrap();
            let mut ctx = codec::context::Context::from_parameters(st.parameters()).map_err(err)?;
            threaded(&mut ctx);
            (ctx.decoder().video().map_err(err)?, q2f(st.time_base()), stream_fps(&st).0)
        };
        Ok(VideoReader { ictx, idx, dec, tb, fps, eof_sent: false, scaler: None })
    }

    pub fn seek(&mut self, t: f64) {
        let ts = (t.max(0.0) * 1_000_000.0) as i64;
        let _ = self.ictx.seek(ts, ..ts);
        self.dec.flush();
        self.eof_sent = false;
    }

    /// Next decoded frame and its time in seconds.
    pub fn next_frame(&mut self) -> Option<(f64, frame::Video)> {
        let mut f = frame::Video::empty();
        let mut errors = 0;
        loop {
            if self.dec.receive_frame(&mut f).is_ok() {
                let ts = f.timestamp().or(f.pts()).unwrap_or(0);
                return Some((ts as f64 * self.tb, f));
            }
            if self.eof_sent {
                return None;
            }
            let mut p = Packet::empty();
            match p.read(&mut self.ictx) {
                Ok(()) => {
                    errors = 0;
                    if p.stream() == self.idx {
                        let _ = self.dec.send_packet(&p);
                    }
                }
                Err(ff::Error::Eof) => {
                    let _ = self.dec.send_eof();
                    self.eof_sent = true;
                }
                Err(_) => {
                    errors += 1;
                    if errors > 1000 {
                        let _ = self.dec.send_eof();
                        self.eof_sent = true;
                    }
                }
            }
        }
    }

    /// Frame shown at time `t`, scaled to fit `maxw` x `maxh`.
    pub fn frame_at(&mut self, t: f64, maxw: u32, maxh: u32) -> Option<RgbaImage> {
        self.seek(t);
        let half = 0.5 / self.fps;
        let mut last: Option<frame::Video> = None;
        while let Some((pts, f)) = self.next_frame() {
            if pts + half >= t {
                return self.to_rgba(&f, maxw, maxh);
            }
            last = Some(f);
        }
        last.and_then(|f| self.to_rgba(&f, maxw, maxh))
    }

    pub fn to_rgba(&mut self, f: &frame::Video, maxw: u32, maxh: u32) -> Option<RgbaImage> {
        let (w, h) = (f.width(), f.height());
        if w == 0 || h == 0 {
            return None;
        }
        let sar = f.aspect_ratio();
        let sar = if sar.numerator() > 0 && sar.denominator() > 0 { q2f(sar) } else { 1.0 };
        let disp_w = w as f64 * sar;
        let scale = (maxw as f64 / disp_w).min(maxh as f64 / h as f64).min(2.0);
        let dw = ((disp_w * scale).round() as u32).max(2);
        let dh = ((h as f64 * scale).round() as u32).max(2);
        let hdr = hdr_kind(f.color_transfer_characteristic());
        let key = (f.format(), w, h, dw, dh, hdr);
        if self.scaler.as_ref().map(|s| s.1) != Some(key) {
            let ctx = if hdr.is_some() {
                hdr_scaler(f, dw, dh, scaling::Flags::BILINEAR).ok()?
            } else {
                scaling::Context::get(f.format(), w, h, Pixel::RGBA, dw, dh, scaling::Flags::BILINEAR).ok()?
            };
            self.scaler = Some((ctx, key));
        }
        let mut out = frame::Video::empty();
        self.scaler.as_mut().unwrap().0.run(f, &mut out).ok()?;
        if let Some(kind) = hdr {
            let (dw, dh) = (dw as usize, dh as usize);
            let mut data = vec![0u8; dw * dh * 4];
            tonemap(kind, out.data(0), out.stride(0), dw, dh, &mut data, dw * 4, 4);
            return Some(RgbaImage { w: dw, h: dh, data });
        }
        let stride = out.stride(0);
        let src = out.data(0);
        let row = dw as usize * 4;
        let mut data = Vec::with_capacity(row * dh as usize);
        for y in 0..dh as usize {
            data.extend_from_slice(&src[y * stride..y * stride + row]);
        }
        Some(RgbaImage { w: dw as usize, h: dh as usize, data })
    }
}

/// Decodes one audio track for the preview, converted to interleaved f32 samples
/// at the sound card's rate and channel count.
pub struct AudioReader {
    ictx: format::context::Input,
    idx: usize,
    dec: decoder::Audio,
    tb: f64,
    rate: u32,
    channels: u16,
    eof_sent: bool,
    resampler: Option<(resampling::Context, (Sample, u64, u32))>,
}

impl AudioReader {
    pub fn open(path: &Path, idx: usize, rate: u32, channels: u16) -> Result<Self, String> {
        let ictx = format::input(&path).map_err(err)?;
        let idx = chosen_audio(&ictx, Some(idx)).ok_or("no such audio track")?;
        let (dec, tb) = {
            let st = ictx.stream(idx).unwrap();
            let ctx = codec::context::Context::from_parameters(st.parameters()).map_err(err)?;
            (ctx.decoder().audio().map_err(err)?, q2f(st.time_base()))
        };
        Ok(AudioReader { ictx, idx, dec, tb, rate, channels: channels.max(1), eof_sent: false, resampler: None })
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    pub fn seek(&mut self, t: f64) {
        let ts = (t.max(0.0) * 1_000_000.0) as i64;
        let _ = self.ictx.seek(ts, ..ts);
        self.dec.flush();
        self.eof_sent = false;
        self.resampler = None; // drop samples buffered from before the seek
    }

    /// Next decoded block: its start time in seconds and interleaved samples.
    pub fn next_samples(&mut self) -> Option<(f64, Vec<f32>)> {
        let mut f = frame::Audio::empty();
        let mut errors = 0;
        loop {
            if self.dec.receive_frame(&mut f).is_ok() {
                let t = f.timestamp().or(f.pts()).unwrap_or(0) as f64 * self.tb;
                match self.convert(&f) {
                    Some(s) if !s.is_empty() => return Some((t, s)),
                    _ => continue,
                }
            }
            if self.eof_sent {
                return None;
            }
            let mut p = Packet::empty();
            match p.read(&mut self.ictx) {
                Ok(()) => {
                    errors = 0;
                    if p.stream() == self.idx {
                        let _ = self.dec.send_packet(&p);
                    }
                }
                Err(ff::Error::Eof) => {
                    let _ = self.dec.send_eof();
                    self.eof_sent = true;
                }
                Err(_) => {
                    errors += 1;
                    if errors > 1000 {
                        let _ = self.dec.send_eof();
                        self.eof_sent = true;
                    }
                }
            }
        }
    }

    fn convert(&mut self, f: &frame::Audio) -> Option<Vec<f32>> {
        let mut layout = f.channel_layout();
        if layout.is_empty() || layout.channels() == 0 {
            layout = ChannelLayout::default(f.channels().max(1) as i32);
        }
        let key = (f.format(), layout.bits(), f.rate());
        if self.resampler.as_ref().map(|r| r.1) != Some(key) {
            let out_layout = ChannelLayout::default(self.channels as i32);
            let ctx = resampling::Context::get(f.format(), layout, f.rate(), Sample::F32(SampleType::Packed), out_layout, self.rate).ok()?;
            self.resampler = Some((ctx, key));
        }
        let mut src = f.clone();
        src.set_channel_layout(layout);
        let mut out = frame::Audio::empty();
        self.resampler.as_mut().unwrap().0.run(&src, &mut out).ok()?;
        let n = out.samples() * self.channels as usize;
        let bytes = &out.data(0)[..n * 4];
        Some(bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect())
    }
}

// --------------------------------------------------------------------------
//  Export
// --------------------------------------------------------------------------
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CutMode {
    Precise,
    Fast,
}

pub struct ExportJob {
    pub src: PathBuf,
    pub out: PathBuf,
    /// Parts of the source to keep, in order: (start, end); end None = until the end.
    pub segments: Vec<(f64, Option<f64>)>,
    pub mode: CutMode,
    pub duration: f64,
    /// Stream index of the audio track to keep; None = no sound in the result.
    pub audio: Option<usize>,
}

/// Returns which video encoder was used (e.g. "GPU – Vulkan"), empty for Fast mode.
pub fn export(job: &ExportJob, progress: &dyn Fn(f32), cancel: &AtomicBool) -> Result<String, String> {
    let r = match job.mode {
        CutMode::Fast => export_copy(job, progress, cancel).map(|_| String::new()),
        CutMode::Precise => export_reencode(job, progress, cancel),
    };
    if r.is_err() {
        let _ = std::fs::remove_file(&job.out);
    }
    r
}

fn mux_options(out: &Path) -> Dictionary<'static> {
    let mut d = Dictionary::new();
    let ext = out.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if matches!(ext.as_str(), "mp4" | "m4v" | "mov") {
        d.set("movflags", "+faststart");
    }
    d
}

fn total_len(job: &ExportJob) -> f64 {
    job.segments.iter().map(|(s, e)| e.unwrap_or(job.duration) - s).sum::<f64>().max(0.001)
}

/// Fast mode: copy compressed packets (no re-encoding). Starts at the keyframe before each START.
fn export_copy(job: &ExportJob, progress: &dyn Fn(f32), cancel: &AtomicBool) -> Result<(), String> {
    let mut ictx = format::input(&job.src).map_err(err)?;
    let mut octx = format::output(&job.out).map_err(err)?;
    let vi = best_video(&ictx);
    let ai = chosen_audio(&ictx, job.audio);
    if vi.is_none() && ai.is_none() {
        return Err("nothing to save: the file has no picture and no sound was chosen".into());
    }
    let n = ictx.nb_streams() as usize;
    let mut map: Vec<Option<usize>> = vec![None; n];
    let mut in_tb = vec![Rational(1, 1); n];
    let mut k = 0;
    for idx in [vi, ai].into_iter().flatten() {
        let ist = ictx.stream(idx).unwrap();
        let mut ost = octx.add_stream(encoder::find(codec::Id::None)).map_err(err)?;
        ost.set_parameters(ist.parameters());
        ost.set_metadata(track_metadata(&ist));
        unsafe {
            (*ost.parameters().as_mut_ptr()).codec_tag = 0;
        }
        map[idx] = Some(k);
        in_tb[idx] = ist.time_base();
        k += 1;
    }
    octx.set_metadata(ictx.metadata().to_owned());
    let mut opts = mux_options(&job.out);
    opts.set("avoid_negative_ts", "make_zero");
    octx.write_header_with(opts).map_err(err)?;
    let out_tb: Vec<Rational> = (0..k).map(|i| octx.stream(i).unwrap().time_base()).collect();

    let total = total_len(job);
    let mut done_before = 0.0;
    let mut offset = 0.0;
    let mut last_dts: Vec<Option<i64>> = vec![None; k];
    for &(s, e) in &job.segments {
        let ts = (s * 1_000_000.0) as i64;
        let _ = ictx.seek(ts, ..ts);
        let mut t0: Option<f64> = if vi.is_none() { Some(s) } else { None };
        let (mut vdone, mut adone) = (vi.is_none(), ai.is_none());
        let mut seg_end = s;
        let mut errors = 0;
        let mut p = Packet::empty();
        while !(vdone && adone) {
            if cancel.load(Ordering::Relaxed) {
                return Err(CANCELLED.into());
            }
            match p.read(&mut ictx) {
                Ok(()) => errors = 0,
                Err(ff::Error::Eof) => break,
                Err(_) => {
                    errors += 1;
                    if errors > 1000 {
                        break;
                    }
                    continue;
                }
            }
            let si = p.stream();
            let Some(oi) = map.get(si).copied().flatten() else { continue };
            let tb = q2f(in_tb[si]);
            let Some(raw) = p.pts().or(p.dts()) else { continue };
            let t = raw as f64 * tb;
            if Some(si) == vi {
                if t0.is_none() {
                    if !p.is_key() {
                        continue;
                    }
                    t0 = Some(t);
                }
                if let Some(e) = e {
                    let d = p.dts().map(|d| d as f64 * tb).unwrap_or(t);
                    if d >= e {
                        vdone = true;
                    }
                    if t >= e {
                        continue;
                    }
                }
            } else {
                let Some(start) = t0 else { continue };
                if t < start {
                    continue;
                }
                if let Some(e) = e {
                    if t >= e {
                        adone = true;
                        continue;
                    }
                }
            }
            let start = t0.unwrap();
            let shift = ((offset - start) / tb).round() as i64;
            p.set_pts(p.pts().map(|x| x + shift));
            p.set_dts(p.dts().map(|x| x + shift));
            p.rescale_ts(in_tb[si], out_tb[oi]);
            // some demuxers (e.g. MKV right after a seek) give no decode time; the muxer's own
            // guess can go backwards at a join, so give one that keeps the order
            if p.dts().is_none() {
                if let Some(pt) = p.pts() {
                    p.set_dts(Some(last_dts[oi].map_or(pt, |ld| (ld + 1).min(pt))));
                }
            }
            if let (Some(d), Some(ld)) = (p.dts(), last_dts[oi]) {
                if d <= ld {
                    p.set_dts(Some(ld + 1));
                    if p.pts().map_or(false, |x| x < ld + 1) {
                        p.set_pts(Some(ld + 1));
                    }
                }
            }
            last_dts[oi] = p.dts();
            let dur = p.duration() as f64 * q2f(out_tb[oi]);
            seg_end = f64::max(seg_end, t + dur);
            p.set_stream(oi);
            p.set_position(-1);
            p.write_interleaved(&mut octx).map_err(err)?;
            progress(((done_before + (t - s).max(0.0)) / total) as f32);
        }
        offset += (seg_end - t0.unwrap_or(s)).max(0.0);
        done_before += e.unwrap_or(job.duration) - s;
    }
    octx.write_trailer().map_err(err)?;
    Ok(())
}

struct VEnc {
    idx: usize,
    dec: decoder::Video,
    enc: encoder::Video,
    in_tb: f64,
    enc_tb: Rational,
    ost: usize,
    pipe: Pipe,
    last_pts: i64,
}

/// FFmpeg scaler that may be moved to the conversion thread (used by one thread at a time).
struct SendScaler(scaling::Context);
unsafe impl Send for SendScaler {}

/// Converts decoded frames into what the encoder takes (and uploads them to the GPU).
struct Converter {
    /// pixel format the encoder (or the GPU upload) wants: YUV420P or NV12
    sw_fmt: Pixel,
    w: u32,
    h: u32,
    hw: Option<std::sync::Arc<HwFrames>>,
    scaler: Option<(SendScaler, (Pixel, u32, u32, Option<Hdr>))>,
    to_yuv: Option<SendScaler>,
}

/// Runs the Converter on its own thread so conversion overlaps decoding and encoding.
struct Pipe {
    tx: Option<std::sync::mpsc::SyncSender<(frame::Video, i64)>>,
    rx: std::sync::mpsc::Receiver<Result<(frame::Video, i64), String>>,
    in_flight: usize,
}

impl Pipe {
    const DEPTH: usize = 4;

    /// Two stages, each on its own thread: convert (all cores) -> upload to GPU (if any).
    fn new(mut conv: Converter) -> Self {
        use std::sync::mpsc::sync_channel;
        let (tx, dl_rx) = sync_channel::<(frame::Video, i64)>(Self::DEPTH);
        let (dl_tx, conv_rx) = sync_channel::<Result<(frame::Video, i64), String>>(2);
        let (conv_tx, up_rx) = sync_channel::<Result<(frame::Video, i64), String>>(2);
        let (up_tx, rx) = sync_channel(Self::DEPTH);
        let hw = conv.hw.take();
        // stage 1: copy frames decoded on the GPU into memory
        std::thread::spawn(move || {
            for (f, pts) in dl_rx {
                let r = if is_hw_format(f.format()) { download(&f).map(|s| (s, pts)) } else { Ok((f, pts)) };
                if dl_tx.send(r).is_err() {
                    break;
                }
            }
        });
        // stage 2: colour conversion / tone mapping (all cores)
        std::thread::spawn(move || {
            for r in conv_rx {
                let r = r.and_then(|(mut f, pts)| {
                    conv.convert(&f).map(|out| (out.unwrap_or_else(|| std::mem::replace(&mut f, frame::Video::empty())), pts))
                });
                if conv_tx.send(r).is_err() {
                    break;
                }
            }
        });
        // stage 3: upload to the GPU encoder (Vulkan)
        std::thread::spawn(move || {
            for r in up_rx {
                let r = match (&hw, r) {
                    (Some(hw), Ok((f, pts))) => hw.upload(&f).map(|g| (g, pts)),
                    (_, r) => r,
                };
                if up_tx.send(r).is_err() {
                    break;
                }
            }
        });
        Pipe { tx: Some(tx), rx, in_flight: 0 }
    }

    /// Queue a frame; returns frames that are ready for the encoder (in order).
    fn submit(&mut self, f: frame::Video, pts: i64) -> Result<Vec<(frame::Video, i64)>, String> {
        let tx = self.tx.as_ref().ok_or("pipe closed")?;
        tx.send((f, pts)).map_err(|_| "conversion thread stopped".to_string())?;
        self.in_flight += 1;
        let mut ready = Vec::new();
        while self.in_flight > Self::DEPTH {
            ready.push(self.rx.recv().map_err(|_| "conversion thread stopped".to_string())??);
            self.in_flight -= 1;
        }
        Ok(ready)
    }

    /// Wait for all queued frames.
    fn drain(&mut self) -> Result<Vec<(frame::Video, i64)>, String> {
        let mut ready = Vec::new();
        while self.in_flight > 0 {
            ready.push(self.rx.recv().map_err(|_| "conversion thread stopped".to_string())??);
            self.in_flight -= 1;
        }
        Ok(ready)
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        self.tx.take(); // ends the conversion thread
    }
}

/// Vulkan device + frame pool used to upload pictures for the Vulkan video encoder.
struct HwFrames {
    device: *mut ff::ffi::AVBufferRef,
    frames: *mut ff::ffi::AVBufferRef,
}
// The frame pool is only used from one thread at a time (the conversion thread uploads,
// the encoder only holds a reference).
unsafe impl Send for HwFrames {}
unsafe impl Sync for HwFrames {}

impl HwFrames {
    fn vulkan(w: u32, h: u32) -> Result<Self, String> {
        use ff::ffi::*;
        unsafe {
            let mut device: *mut AVBufferRef = std::ptr::null_mut();
            let r = av_hwdevice_ctx_create(&mut device, AVHWDeviceType::AV_HWDEVICE_TYPE_VULKAN, std::ptr::null(), std::ptr::null_mut(), 0);
            if r < 0 || device.is_null() {
                return Err(format!("Vulkan device: {}", ff::Error::from(r)));
            }
            let mut frames = av_hwframe_ctx_alloc(device);
            if frames.is_null() {
                av_buffer_unref(&mut device);
                return Err("Vulkan frames: out of memory".into());
            }
            let fc = (*frames).data as *mut AVHWFramesContext;
            (*fc).format = AVPixelFormat::AV_PIX_FMT_VULKAN;
            (*fc).sw_format = AVPixelFormat::AV_PIX_FMT_NV12;
            (*fc).width = w as i32;
            (*fc).height = h as i32;
            let r = av_hwframe_ctx_init(frames);
            if r < 0 {
                av_buffer_unref(&mut frames);
                av_buffer_unref(&mut device);
                return Err(format!("Vulkan frames: {}", ff::Error::from(r)));
            }
            Ok(HwFrames { device, frames })
        }
    }

    /// Copy a software NV12 frame to a new GPU frame.
    fn upload(&self, sw: &frame::Video) -> Result<frame::Video, String> {
        unsafe {
            let mut hw = frame::Video::empty();
            let r = ff::ffi::av_hwframe_get_buffer(self.frames, hw.as_mut_ptr(), 0);
            if r < 0 {
                return Err(format!("GPU frame: {}", ff::Error::from(r)));
            }
            let r = ff::ffi::av_hwframe_transfer_data(hw.as_mut_ptr(), sw.as_ptr(), 0);
            if r < 0 {
                return Err(format!("GPU upload: {}", ff::Error::from(r)));
            }
            Ok(hw)
        }
    }
}

impl Drop for HwFrames {
    fn drop(&mut self) {
        unsafe {
            ff::ffi::av_buffer_unref(&mut self.frames);
            ff::ffi::av_buffer_unref(&mut self.device);
        }
    }
}

/// H.264 encoders in order of preference (user's choice: Vulkan > NVENC > Direct3D-based),
/// the CPU encoder x264 is the always-available fallback.
/// Note: Vulkan and Direct3D make the graphics driver keep a small shader/pipeline cache in
/// %LOCALAPPDATA% (driver behaviour, accepted by the user); NVENC and x264 write nothing.
const VIDEO_ENCODERS: [(&str, &str); 5] = [
    ("h264_vulkan", "GPU – Vulkan"),
    ("h264_nvenc", "GPU – NVIDIA NVENC"),
    ("h264_amf", "GPU – AMD AMF"),
    ("h264_mf", "GPU – Media Foundation"),
    ("libx264", "CPU – x264"),
];

/// GPU decoders in order of preference: Vulkan > NVIDIA (CUDA/NVDEC) > Direct3D 11.
const HW_DECODERS: [ff::ffi::AVHWDeviceType; 3] = [
    ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VULKAN,
    ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
    ff::ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
];

struct VideoSetup<'a> {
    dec: &'a decoder::Video,
    w: u32,
    h: u32,
    fps: Rational,
    global: bool,
}

/// Try to open one encoder; returns the opened encoder, its input pixel format and GPU frames.
fn open_video_encoder(name: &str, s: &VideoSetup) -> Result<(encoder::Video, Pixel, Option<HwFrames>), String> {
    let codec = encoder::find_by_name(name).ok_or("not built in")?;
    let mut enc = codec::context::Context::new_with_codec(codec).encoder().video().map_err(err)?;
    enc.set_width(s.w);
    enc.set_height(s.h);
    enc.set_aspect_ratio(s.dec.aspect_ratio());
    if hdr_kind(s.dec.color_transfer_characteristic()).is_some() {
        // HDR source is tone-mapped to standard (SDR) BT.709 video
        enc.set_colorspace(ff::color::Space::BT709);
        enc.set_color_primaries(ff::color::Primaries::BT709);
        enc.set_color_transfer_characteristic(ff::color::TransferCharacteristic::BT709);
        enc.set_color_range(ff::color::Range::MPEG);
    } else {
        enc.set_colorspace(s.dec.color_space());
        enc.set_color_primaries(s.dec.color_primaries());
        enc.set_color_transfer_characteristic(s.dec.color_transfer_characteristic());
        enc.set_color_range(s.dec.color_range());
    }
    enc.set_frame_rate(Some(s.fps));
    enc.set_time_base(Rational(s.fps.denominator(), s.fps.numerator()));
    enc.set_gop((q2f(s.fps) * 2.0).round().max(1.0) as u32);
    if s.global {
        enc.set_flags(codec::Flags::GLOBAL_HEADER);
    }
    let mut o = Dictionary::new();
    let mut hw = None;
    let sw_fmt = match name {
        "h264_vulkan" => {
            let frames = HwFrames::vulkan(s.w, s.h)?;
            unsafe {
                let c = enc.as_mut_ptr();
                (*c).pix_fmt = ff::ffi::AVPixelFormat::AV_PIX_FMT_VULKAN;
                (*c).hw_frames_ctx = ff::ffi::av_buffer_ref(frames.frames);
            }
            hw = Some(frames);
            o.set("rc_mode", "cqp");
            o.set("qp", "20");
            o.set("tune", "hq");
            o.set("usage", "transcode");
            Pixel::NV12
        }
        "h264_nvenc" => {
            enc.set_format(Pixel::YUV420P);
            o.set("preset", "p5");
            o.set("tune", "hq");
            o.set("rc", "vbr");
            o.set("cq", "20");
            o.set("b", "0");
            Pixel::YUV420P
        }
        "h264_amf" => {
            enc.set_format(Pixel::NV12);
            o.set("quality", "quality");
            o.set("rc", "cqp");
            o.set("qp_i", "20");
            o.set("qp_p", "21");
            o.set("qp_b", "22");
            Pixel::NV12
        }
        "h264_mf" => {
            enc.set_format(Pixel::NV12);
            o.set("hw_encoding", "1");
            o.set("rate_control", "quality");
            o.set("quality", "70");
            Pixel::NV12
        }
        _ => {
            enc.set_format(Pixel::YUV420P);
            o.set("crf", "18");
            o.set("preset", "veryfast");
            Pixel::YUV420P
        }
    };
    let enc = enc.open_with(o).map_err(err)?;
    Ok((enc, sw_fmt, hw))
}

struct AEnc {
    idx: usize,
    dec: decoder::Audio,
    enc: encoder::Audio,
    in_tb: f64,
    rate: u32,
    ost: usize,
    frame_size: usize,
    resampler: Option<(resampling::Context, (Sample, u64, u32))>,
    fifo: [Vec<f32>; 2],
    written: i64,
}

const AAC_RATES: [u32; 12] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000];

fn write_encoded(enc: &mut encoder::Encoder, enc_tb: Rational, ost: usize, ost_tb: Rational, octx: &mut format::context::Output) -> Result<(), String> {
    let mut p = Packet::empty();
    while enc.receive_packet(&mut p).is_ok() {
        p.set_stream(ost);
        p.rescale_ts(enc_tb, ost_tb);
        p.write_interleaved(octx).map_err(err)?;
    }
    Ok(())
}

/// Precise mode: decode, keep exactly the wanted time ranges, encode H.264 + AAC.
fn export_reencode(job: &ExportJob, progress: &dyn Fn(f32), cancel: &AtomicBool) -> Result<String, String> {
    let mut ictx = format::input(&job.src).map_err(err)?;
    let mut octx = format::output(&job.out).map_err(err)?;
    let global = octx.format().flags().contains(format::Flags::GLOBAL_HEADER);
    let vi = best_video(&ictx);
    let ai = chosen_audio(&ictx, job.audio);
    if vi.is_none() && ai.is_none() {
        return Err("nothing to save: the file has no picture and no sound was chosen".into());
    }

    let mut v: Option<VEnc> = None;
    let mut encoder_used = String::new();
    if let Some(i) = vi {
        let ist = ictx.stream(i).unwrap();
        let mut dctx = codec::context::Context::from_parameters(ist.parameters()).map_err(err)?;
        if !enable_hw_decode(&mut dctx) {
            threaded(&mut dctx);
        }
        let dec = match dctx.decoder().video() {
            Ok(d) => d,
            Err(_) => {
                // GPU decoder could not be opened: plain CPU decoding
                let mut c = codec::context::Context::from_parameters(ist.parameters()).map_err(err)?;
                threaded(&mut c);
                c.decoder().video().map_err(err)?
            }
        };
        let (_, fps_r) = stream_fps(&ist);
        let setup = VideoSetup { dec: &dec, w: dec.width() & !1, h: dec.height() & !1, fps: fps_r, global };
        // tests can force one encoder; the real program ignores this
        let only = if cfg!(test) { std::env::var("VIDEOCLIPPER_ENCODER").ok() } else { None };
        let mut opened = None;
        let mut tried = Vec::new();
        for (name, label) in VIDEO_ENCODERS {
            if only.as_deref().is_some_and(|o| o != name) {
                continue;
            }
            match open_video_encoder(name, &setup) {
                Ok(r) => {
                    opened = Some((r, label));
                    break;
                }
                Err(e) => tried.push(format!("{name}: {e}")),
            }
        }
        let Some(((enc, sw_fmt, hw), label)) = opened else {
            return Err(format!("No H.264 encoder could be started.\n{}", tried.join("\n")));
        };
        encoder_used = label.to_string();
        let enc_tb = Rational(fps_r.denominator(), fps_r.numerator());
        let mut ost = octx.add_stream(encoder::find(codec::Id::H264)).map_err(err)?;
        let ost_idx = ost.index();
        ost.set_parameters(&enc);
        ost.set_time_base(enc_tb);
        ost.set_metadata(track_metadata(&ist));
        let conv = Converter { sw_fmt, w: enc.width(), h: enc.height(), hw: hw.map(std::sync::Arc::new), scaler: None, to_yuv: None };
        v = Some(VEnc {
            idx: i,
            dec,
            enc,
            in_tb: q2f(ist.time_base()),
            enc_tb,
            ost: ost_idx,
            pipe: Pipe::new(conv),
            last_pts: i64::MIN,
        });
    }

    let mut a: Option<AEnc> = None;
    if let Some(i) = ai {
        let ist = ictx.stream(i).unwrap();
        let dctx = codec::context::Context::from_parameters(ist.parameters()).map_err(err)?;
        let dec = dctx.decoder().audio().map_err(err)?;
        let rate = if AAC_RATES.contains(&dec.rate()) { dec.rate() } else { 48000 };
        let codec = encoder::find(codec::Id::AAC).ok_or("AAC encoder not available")?;
        let mut ost = octx.add_stream(codec).map_err(err)?;
        let ost_idx = ost.index();
        let mut enc = codec::context::Context::new_with_codec(codec).encoder().audio().map_err(err)?;
        enc.set_rate(rate as i32);
        enc.set_channel_layout(ChannelLayout::STEREO);
        enc.set_format(Sample::F32(SampleType::Planar));
        enc.set_bit_rate(192_000);
        enc.set_time_base(Rational(1, rate as i32));
        if global {
            enc.set_flags(codec::Flags::GLOBAL_HEADER);
        }
        let enc = enc.open().map_err(err)?;
        let frame_size = (enc.frame_size() as usize).max(1);
        ost.set_parameters(&enc);
        ost.set_time_base(Rational(1, rate as i32));
        ost.set_metadata(track_metadata(&ist));
        a = Some(AEnc { idx: i, dec, enc, in_tb: q2f(ist.time_base()), rate, ost: ost_idx, frame_size, resampler: None, fifo: [Vec::new(), Vec::new()], written: 0 });
    }

    octx.set_metadata(ictx.metadata().to_owned());
    octx.write_header_with(mux_options(&job.out)).map_err(err)?;
    let ost_tb: Vec<Rational> = (0..octx.nb_streams() as usize).map(|i| octx.stream(i).unwrap().time_base()).collect();

    let total = total_len(job);
    let mut done_before = 0.0;
    let mut offset = 0.0;
    for &(s, e) in &job.segments {
        let end = e.unwrap_or(f64::INFINITY);
        let ts = (s * 1_000_000.0) as i64;
        let _ = ictx.seek(ts, ..ts);
        if let Some(v) = v.as_mut() {
            v.dec.flush();
        }
        if let Some(a) = a.as_mut() {
            a.dec.flush();
            // keep audio aligned with the video timeline of this segment
            let want = (offset * a.rate as f64).round() as i64;
            let have = a.written + a.fifo[0].len() as i64;
            if want > have {
                for ch in a.fifo.iter_mut() {
                    ch.extend(std::iter::repeat(0.0).take((want - have) as usize));
                }
            }
        }
        let (mut vdone, mut adone) = (v.is_none(), a.is_none());
        let mut errors = 0;
        let mut eof = false;
        let mut p = Packet::empty();
        while !(vdone && adone) && !eof {
            if cancel.load(Ordering::Relaxed) {
                return Err(CANCELLED.into());
            }
            let mut feed_v = false;
            let mut feed_a = false;
            match p.read(&mut ictx) {
                Ok(()) => {
                    errors = 0;
                    if v.as_ref().map_or(false, |v| v.idx == p.stream()) && !vdone {
                        let _ = v.as_mut().unwrap().dec.send_packet(&p);
                        feed_v = true;
                    } else if a.as_ref().map_or(false, |a| a.idx == p.stream()) && !adone {
                        let _ = a.as_mut().unwrap().dec.send_packet(&p);
                        feed_a = true;
                    }
                }
                Err(ff::Error::Eof) => {
                    eof = true;
                    if let Some(v) = v.as_mut() {
                        let _ = v.dec.send_eof();
                    }
                    if let Some(a) = a.as_mut() {
                        let _ = a.dec.send_eof();
                    }
                    feed_v = v.is_some();
                    feed_a = a.is_some();
                }
                Err(_) => {
                    errors += 1;
                    if errors > 1000 {
                        eof = true;
                    }
                    continue;
                }
            }
            if feed_v {
                let v = v.as_mut().unwrap();
                let mut f = frame::Video::empty();
                while v.dec.receive_frame(&mut f).is_ok() {
                    let t = f.timestamp().or(f.pts()).unwrap_or(0) as f64 * v.in_tb;
                    if t >= end {
                        vdone = true;
                        continue;
                    }
                    if t < s - 1e-4 {
                        continue;
                    }
                    let decoded = std::mem::replace(&mut f, frame::Video::empty());
                    encode_video(v, decoded, t - s + offset, &mut octx, &ost_tb)?;
                    progress(((done_before + (t - s)) / total) as f32);
                }
            }
            if feed_a {
                let a = a.as_mut().unwrap();
                let mut f = frame::Audio::empty();
                while a.dec.receive_frame(&mut f).is_ok() {
                    let t = f.timestamp().or(f.pts()).unwrap_or(0) as f64 * a.in_tb;
                    if t >= end {
                        adone = true;
                        continue;
                    }
                    push_audio(a, &f, t, s, end)?;
                    encode_audio_fifo(a, false, &mut octx, &ost_tb)?;
                    if v.is_none() {
                        progress(((done_before + (t - s).max(0.0)) / total) as f32);
                    }
                }
            }
        }
        offset += end.min(job.duration) - s;
        done_before += end.min(job.duration) - s;
    }

    if let Some(a) = a.as_mut() {
        encode_audio_fifo(a, true, &mut octx, &ost_tb)?;
        let _ = a.enc.send_eof();
        let (tb, ost) = (Rational(1, a.rate as i32), a.ost);
        write_encoded(&mut a.enc, tb, ost, ost_tb[ost], &mut octx)?;
    }
    if let Some(v) = v.as_mut() {
        let rest = v.pipe.drain()?;
        send_video(v, rest, &mut octx, &ost_tb)?;
        let _ = v.enc.send_eof();
        let (tb, ost) = (v.enc_tb, v.ost);
        write_encoded(&mut v.enc, tb, ost, ost_tb[ost], &mut octx)?;
    }
    octx.write_trailer().map_err(err)?;
    Ok(encoder_used)
}

fn is_hw_format(p: Pixel) -> bool {
    let fmt: ff::ffi::AVPixelFormat = p.into();
    unsafe {
        let d = ff::ffi::av_pix_fmt_desc_get(fmt);
        !d.is_null() && ((*d).flags & ff::ffi::AV_PIX_FMT_FLAG_HWACCEL as u64) != 0
    }
}

/// Copy a frame decoded on the GPU into normal memory (keeps colour info and timestamps).
fn download(hw: &frame::Video) -> Result<frame::Video, String> {
    unsafe {
        let mut sw = frame::Video::empty();
        let r = ff::ffi::av_hwframe_transfer_data(sw.as_mut_ptr(), hw.as_ptr(), 0);
        if r < 0 {
            return Err(format!("GPU download: {}", ff::Error::from(r)));
        }
        ff::ffi::av_frame_copy_props(sw.as_mut_ptr(), hw.as_ptr());
        Ok(sw)
    }
}

/// GPU video decoding, first available of HW_DECODERS that supports this codec.
/// Returns false if none fits, in which case the normal (multi-threaded) CPU decoder is used.
fn enable_hw_decode(ctx: &mut codec::context::Context) -> bool {
    if cfg!(test) && std::env::var("VIDEOCLIPPER_NO_HWDEC").is_ok() {
        return false;
    }
    unsafe {
        let c = ctx.as_mut_ptr();
        // small pictures decode faster on the CPU (GPU round-trip costs more than it saves);
        // measured: SD XviD 87 s with GPU vs 65 s with CPU decoding, 4K HEVC 49 -> 35 ms/frame
        if ((*c).width as i64) * ((*c).height as i64) < 1_500_000 {
            return false;
        }
        let codec = ff::ffi::avcodec_find_decoder((*c).codec_id);
        if codec.is_null() {
            return false;
        }
        for dev_type in HW_DECODERS {
            // does FFmpeg have a GPU decoder of this kind for this codec?
            let mut supported = false;
            let mut i = 0;
            loop {
                let cfg = ff::ffi::avcodec_get_hw_config(codec, i);
                if cfg.is_null() {
                    break;
                }
                if (*cfg).device_type == dev_type && ((*cfg).methods & ff::ffi::AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as i32) != 0 {
                    supported = true;
                    break;
                }
                i += 1;
            }
            if !supported {
                continue;
            }
            let mut dev: *mut ff::ffi::AVBufferRef = std::ptr::null_mut();
            let r = ff::ffi::av_hwdevice_ctx_create(&mut dev, dev_type, std::ptr::null(), std::ptr::null_mut(), 0);
            if r < 0 || dev.is_null() {
                continue;
            }
            (*c).hw_device_ctx = dev; // the codec context now owns this reference
            (*c).thread_count = 1;
            // a few extra surfaces because frames stay in the conversion pipeline for a while
            (*c).extra_hw_frames = (Pipe::DEPTH * 2 + 4) as i32;
            return true;
        }
        false
    }
}

impl Converter {
    /// Turn a decoded frame into what the encoder takes: 8-bit 4:2:0 (YUV420P or NV12).
    /// `None` = use the decoded frame as it is.
    fn convert(&mut self, f: &frame::Video) -> Result<Option<frame::Video>, String> {
        // frame decoded on the GPU: copy it to memory first
        if is_hw_format(f.format()) {
            let sw = download(f)?;
            return Ok(Some(self.convert(&sw)?.unwrap_or(sw)));
        }
        let hdr = hdr_kind(f.color_transfer_characteristic());
        let (w, h) = (self.w, self.h);
        let same_size = f.width() >= w && f.height() >= h && f.width() - w <= 1 && f.height() - h <= 1;

        // 1) nothing to convert
        if hdr.is_none() && f.format() == self.sw_fmt && f.width() == w && f.height() == h {
            return Ok(None);
        }
        // 2) HDR 10-bit 4:2:0 at original size: own all-cores conversion + tone mapping
        let p010 = f.format() == Pixel::P010LE;
        if let (Some(kind), Pixel::YUV420P10LE | Pixel::P010LE, true) = (hdr, f.format(), same_size) {
            let mut out = frame::Video::new(self.sw_fmt, w, h);
            let nv12 = self.sw_fmt == Pixel::NV12;
            let dst = unsafe {
                let p = out.as_mut_ptr();
                Dst420 {
                    y: (*p).data[0],
                    ys: (*p).linesize[0] as usize,
                    u: (*p).data[1],
                    us: (*p).linesize[1] as usize,
                    v: if nv12 { std::ptr::null_mut() } else { (*p).data[2] },
                    vs: if nv12 { 0 } else { (*p).linesize[2] as usize },
                    nv12,
                }
            };
            let full = f.color_range() == ff::color::Range::JPEG;
            unsafe {
                let v_plane = if p010 { (f.data(1), f.stride(1)) } else { (f.data(2), f.stride(2)) };
                hdr420p10_to_sdr420(kind, full, p010, (f.data(0), f.stride(0)), (f.data(1), f.stride(1)), v_plane, w as usize, h as usize, &dst);
            }
            return Ok(Some(out));
        }
        // 3) everything else: FFmpeg's scaler (HDR via RGB + tone mapping)
        let key = (f.format(), f.width(), f.height(), hdr);
        if self.scaler.as_ref().map(|s| s.1) != Some(key) {
            let ctx = if hdr.is_some() {
                hdr_scaler(f, w, h, scaling::Flags::BICUBIC).map_err(err)?
            } else {
                scaling::Context::get(f.format(), f.width(), f.height(), self.sw_fmt, w, h, scaling::Flags::BICUBIC).map_err(err)?
            };
            self.scaler = Some((SendScaler(ctx), key));
        }
        let mut out = frame::Video::empty();
        if let Some(kind) = hdr {
            let mut rgb48 = frame::Video::empty();
            self.scaler.as_mut().unwrap().0 .0.run(f, &mut rgb48).map_err(err)?;
            let mut rgb = frame::Video::new(Pixel::RGB24, w, h);
            let stride = rgb.stride(0);
            tonemap(kind, rgb48.data(0), rgb48.stride(0), w as usize, h as usize, rgb.data_mut(0), stride, 3);
            if self.to_yuv.is_none() {
                let mut c = scaling::Context::get(Pixel::RGB24, w, h, self.sw_fmt, w, h, scaling::Flags::BICUBIC).map_err(err)?;
                unsafe {
                    let c709 = ff::ffi::sws_getCoefficients(ff::ffi::SWS_CS_ITU709 as i32);
                    ff::ffi::sws_setColorspaceDetails(c.as_mut_ptr(), c709, 1, c709, 0, 0, 1 << 16, 1 << 16);
                }
                self.to_yuv = Some(SendScaler(c));
            }
            self.to_yuv.as_mut().unwrap().0.run(&rgb, &mut out).map_err(err)?;
        } else {
            self.scaler.as_mut().unwrap().0 .0.run(f, &mut out).map_err(err)?;
        }
        Ok(Some(out))
    }
}

/// Queue a decoded frame for conversion; encode whatever the conversion thread has finished.
fn encode_video(v: &mut VEnc, f: frame::Video, out_t: f64, octx: &mut format::context::Output, ost_tb: &[Rational]) -> Result<(), String> {
    let mut pts = (out_t / q2f(v.enc_tb)).round() as i64;
    if pts <= v.last_pts {
        pts = v.last_pts + 1;
    }
    v.last_pts = pts;
    let t0 = std::time::Instant::now();
    let ready = v.pipe.submit(f, pts)?;
    PROF_WAIT.fetch_add(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
    let t0 = std::time::Instant::now();
    let r = send_video(v, ready, octx, ost_tb);
    PROF_ENCODE.fetch_add(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
    r
}

/// Time spent (µs) waiting for the conversion thread / in the encoder (for profiling).
pub static PROF_WAIT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static PROF_ENCODE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn send_video(v: &mut VEnc, frames: Vec<(frame::Video, i64)>, octx: &mut format::context::Output, ost_tb: &[Rational]) -> Result<(), String> {
    for (mut fr, pts) in frames {
        fr.set_pts(Some(pts));
        fr.set_kind(picture::Type::None);
        v.enc.send_frame(&fr).map_err(err)?;
        let (tb, ost) = (v.enc_tb, v.ost);
        write_encoded(&mut v.enc, tb, ost, ost_tb[ost], octx)?;
    }
    Ok(())
}

/// Resample to stereo float and append only the samples inside [s, end) to the FIFO.
fn push_audio(a: &mut AEnc, f: &frame::Audio, t: f64, s: f64, end: f64) -> Result<(), String> {
    let mut layout = f.channel_layout();
    if layout.is_empty() || layout.channels() == 0 {
        layout = ChannelLayout::default(f.channels().max(1) as i32);
    }
    let key = (f.format(), layout.bits(), f.rate());
    if a.resampler.as_ref().map(|r| r.1) != Some(key) {
        let ctx = resampling::Context::get(f.format(), layout, f.rate(), Sample::F32(SampleType::Planar), ChannelLayout::STEREO, a.rate)
            .map_err(err)?;
        a.resampler = Some((ctx, key));
    }
    let mut src = f.clone();
    src.set_channel_layout(layout);
    let mut out = frame::Audio::empty();
    a.resampler.as_mut().unwrap().0.run(&src, &mut out).map_err(err)?;
    let n = out.samples();
    if n == 0 {
        return Ok(());
    }
    let r = a.rate as f64;
    let k0 = (((s - t) * r).ceil().max(0.0) as usize).min(n);
    let k1 = if end.is_finite() { (((end - t) * r).floor().max(0.0) as usize).min(n) } else { n };
    if k1 <= k0 {
        return Ok(());
    }
    for ch in 0..2 {
        let plane: &[f32] = out.plane(ch);
        a.fifo[ch].extend_from_slice(&plane[k0..k1]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    //! Run with: VC_TEST_VIDEO=<file> VC_TEST_OUT=<dir> cargo test --release -- --nocapture
    use super::*;

    #[test]
    fn color_info() {
        let Ok(src) = std::env::var("VC_COLOR_VIDEO") else { return };
        init();
        let at: f64 = std::env::var("VC_COLOR_AT").ok().and_then(|s| s.parse().ok()).unwrap_or(60.0);
        let mut r = VideoReader::open(Path::new(&src)).unwrap();
        r.seek(at);
        let (_, f) = r.next_frame().unwrap();
        println!(
            "format={:?} transfer={:?} primaries={:?} space={:?} range={:?}",
            f.format(),
            f.color_transfer_characteristic(),
            f.color_primaries(),
            f.color_space(),
            f.color_range()
        );
        let Ok(out_dir) = std::env::var("VC_TEST_OUT") else { return };
        let t = std::time::Instant::now();
        let img = r.frame_at(at, 960, 540).unwrap();
        println!("preview frame {}x{} in {:.0} ms", img.w, img.h, t.elapsed().as_secs_f64() * 1000.0);
        write_bmp(&PathBuf::from(&out_dir).join("hdr_preview.bmp"), &img);
        // precise export of 5 s, then look at a frame of the result
        let info = probe(Path::new(&src)).unwrap();
        let out = PathBuf::from(&out_dir).join("hdr_precise.mp4");
        let job = ExportJob { src: PathBuf::from(&src), out: out.clone(), segments: vec![(at, Some(at + 5.0))], mode: CutMode::Precise, duration: info.duration, audio: info.default_audio };
        let t = std::time::Instant::now();
        export(&job, &|_| {}, &AtomicBool::new(false)).unwrap();
        println!("precise 5 s of 4K HDR exported in {:.1} s", t.elapsed().as_secs_f64());
        let mut r2 = VideoReader::open(&out).unwrap();
        let img2 = r2.frame_at(0.0, 960, 540).unwrap();
        let (_, f2) = { r2.seek(0.0); r2.next_frame().unwrap() };
        println!("output: format={:?} transfer={:?} primaries={:?}", f2.format(), f2.color_transfer_characteristic(), f2.color_primaries());
        write_bmp(&PathBuf::from(&out_dir).join("hdr_output.bmp"), &img2);
    }

    #[test]
    fn profile_phases() {
        let Ok(src) = std::env::var("VC_PROFILE_VIDEO") else { return };
        init();
        let n = 96;
        // 1) decode only
        let mut r = VideoReader::open(Path::new(&src)).unwrap();
        r.seek(600.0);
        let t = std::time::Instant::now();
        let mut frames = Vec::new();
        for _ in 0..n {
            frames.push(r.next_frame().unwrap().1);
        }
        let dec = t.elapsed().as_secs_f64();
        // 2) colour conversion (+ tone mapping for HDR) at full size
        let f0 = &frames[0];
        let (w, h) = (f0.width() & !1, f0.height() & !1);
        let hdr = hdr_kind(f0.color_transfer_characteristic());
        let t = std::time::Instant::now();
        let mut sws_t = 0.0;
        let mut tm_t = 0.0;
        let mut sc = if hdr.is_some() { hdr_scaler(f0, w, h, scaling::Flags::BICUBIC).unwrap() } else {
            scaling::Context::get(f0.format(), f0.width(), f0.height(), Pixel::YUV420P, w, h, scaling::Flags::BICUBIC).unwrap()
        };
        let mut to_yuv = scaling::Context::get(Pixel::RGB24, w, h, Pixel::YUV420P, w, h, scaling::Flags::BICUBIC).unwrap();
        for f in &frames {
            let a = std::time::Instant::now();
            let mut o = frame::Video::empty();
            sc.run(f, &mut o).unwrap();
            sws_t += a.elapsed().as_secs_f64();
            if let Some(k) = hdr {
                let a = std::time::Instant::now();
                let mut rgb = frame::Video::new(Pixel::RGB24, w, h);
                let st = rgb.stride(0);
                tonemap(k, o.data(0), o.stride(0), w as usize, h as usize, rgb.data_mut(0), st, 3);
                tm_t += a.elapsed().as_secs_f64();
                let a = std::time::Instant::now();
                let mut y = frame::Video::empty();
                to_yuv.run(&rgb, &mut y).unwrap();
                sws_t += a.elapsed().as_secs_f64();
            }
        }
        let conv = t.elapsed().as_secs_f64();
        if let (Some(k), Pixel::YUV420P10LE) = (hdr, f0.format()) {
            let a = std::time::Instant::now();
            for f in &frames {
                let mut out = frame::Video::new(Pixel::NV12, w, h);
                let dst = unsafe {
                    let p = out.as_mut_ptr();
                    Dst420 { y: (*p).data[0], ys: (*p).linesize[0] as usize, u: (*p).data[1], us: (*p).linesize[1] as usize, v: std::ptr::null_mut(), vs: 0, nv12: true }
                };
                unsafe { hdr420p10_to_sdr420(k, false, false, (f.data(0), f.stride(0)), (f.data(1), f.stride(1)), (f.data(2), f.stride(2)), w as usize, h as usize, &dst) };
            }
            println!("own HDR->NV12 conversion: {:.1} ms/frame", a.elapsed().as_secs_f64() * 1000.0 / n as f64);
        }
        println!("{n} frames {w}x{h}: decode {:.0} ms/frame, convert {:.0} ms/frame (swscale {:.0}, tonemap {:.0})",
            dec * 1000.0 / n as f64, conv * 1000.0 / n as f64, sws_t * 1000.0 / n as f64, tm_t * 1000.0 / n as f64);
        // 3) full export of the same 4 s
        let Ok(out_dir) = std::env::var("VC_TEST_OUT") else { return };
        let info = probe(Path::new(&src)).unwrap();
        let out = PathBuf::from(&out_dir).join("profile.mp4");
        let job = ExportJob { src: PathBuf::from(&src), out, segments: vec![(600.0, Some(604.0))], mode: CutMode::Precise, duration: info.duration, audio: info.default_audio };
        let t = std::time::Instant::now();
        export(&job, &|_| {}, &AtomicBool::new(false)).unwrap();
        let fps = info.fps;
        let nf = 4.0 * fps;
        println!(
            "  of which: waiting for conversion {:.0} ms/frame, encoder {:.0} ms/frame, rest (decode, audio, mux) {:.0} ms/frame",
            PROF_WAIT.load(Ordering::Relaxed) as f64 / 1000.0 / nf,
            PROF_ENCODE.load(Ordering::Relaxed) as f64 / 1000.0 / nf,
            (t.elapsed().as_secs_f64() * 1000.0 - (PROF_WAIT.load(Ordering::Relaxed) + PROF_ENCODE.load(Ordering::Relaxed)) as f64 / 1000.0) / nf
        );
        println!("full export: {:.0} ms/frame ({:.1}x slower than real time)", t.elapsed().as_secs_f64() * 1000.0 / (4.0 * fps), t.elapsed().as_secs_f64() / 4.0);
    }

    fn write_bmp(path: &Path, img: &RgbaImage) {
        let (w, h) = (img.w as u32, img.h as u32);
        let row = (w * 3).div_ceil(4) * 4;
        let size = 54 + row * h;
        let mut b = Vec::with_capacity(size as usize);
        b.extend_from_slice(b"BM");
        for v in [size, 0, 54, 40] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend_from_slice(&(w as i32).to_le_bytes());
        b.extend_from_slice(&(-(h as i32)).to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&24u16.to_le_bytes());
        for v in [0u32, row * h, 2835, 2835, 0, 0] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        for y in 0..img.h {
            let start = b.len();
            for x in 0..img.w {
                let p = &img.data[(y * img.w + x) * 4..];
                b.extend_from_slice(&[p[2], p[1], p[0]]);
            }
            b.resize(start + row as usize, 0);
        }
        std::fs::write(path, b).unwrap();
    }

    /// Writes a test video: moving grey picture + two sound tracks with different tones
    /// (track 1: 440 Hz stereo "eng"/"Main", track 2: 1000 Hz mono "cze"/"Commentary").
    fn make_multi_audio(path: &Path, secs: f64) {
        let mut octx = format::output(&path).unwrap();
        let global = octx.format().flags().contains(format::Flags::GLOBAL_HEADER);
        let vcodec = encoder::find_by_name("libx264").unwrap();
        let mut ve = codec::context::Context::new_with_codec(vcodec).encoder().video().unwrap();
        ve.set_width(320);
        ve.set_height(240);
        ve.set_format(Pixel::YUV420P);
        ve.set_time_base(Rational(1, 25));
        ve.set_frame_rate(Some(Rational(25, 1)));
        ve.set_gop(25);
        if global {
            ve.set_flags(codec::Flags::GLOBAL_HEADER);
        }
        let mut ve = ve.open_with(Dictionary::new()).unwrap();
        let mut vs = octx.add_stream(vcodec).unwrap();
        vs.set_parameters(&ve);
        vs.set_time_base(Rational(1, 25));

        let acodec = encoder::find(codec::Id::AAC).unwrap();
        let specs = [(440.0f32, ChannelLayout::STEREO, "eng", "Main"), (1000.0, ChannelLayout::MONO, "cze", "Commentary")];
        let mut aencs = Vec::new();
        for (freq, layout, lang, title) in specs {
            let mut ae = codec::context::Context::new_with_codec(acodec).encoder().audio().unwrap();
            ae.set_rate(48000);
            ae.set_channel_layout(layout);
            ae.set_format(Sample::F32(SampleType::Planar));
            ae.set_bit_rate(128_000);
            ae.set_time_base(Rational(1, 48000));
            if global {
                ae.set_flags(codec::Flags::GLOBAL_HEADER);
            }
            let ae = ae.open().unwrap();
            let mut st = octx.add_stream(acodec).unwrap();
            st.set_parameters(&ae);
            st.set_time_base(Rational(1, 48000));
            let mut md = Dictionary::new();
            md.set("language", lang);
            md.set("title", title);
            st.set_metadata(md);
            aencs.push((ae, st.index(), freq, layout, 0i64));
        }
        octx.write_header().unwrap();
        let ost_tb: Vec<Rational> = (0..octx.nb_streams() as usize).map(|i| octx.stream(i).unwrap().time_base()).collect();
        let frames = (secs * 25.0) as i64;
        for i in 0..frames {
            let mut f = frame::Video::new(Pixel::YUV420P, 320, 240);
            f.data_mut(0).fill(((i * 7) % 200 + 20) as u8);
            f.data_mut(1).fill(128);
            f.data_mut(2).fill(128);
            f.set_pts(Some(i));
            ve.send_frame(&f).unwrap();
            write_encoded(&mut ve, Rational(1, 25), 0, ost_tb[0], &mut octx).unwrap();
            for (ae, ost, freq, layout, written) in aencs.iter_mut() {
                let n = ae.frame_size() as usize;
                while *written < (i + 1) * 1920 {
                    let mut fr = frame::Audio::new(Sample::F32(SampleType::Planar), n, *layout);
                    fr.set_rate(48000);
                    for ch in 0..layout.channels() as usize {
                        let p: &mut [f32] = fr.plane_mut(ch);
                        for (k, s) in p.iter_mut().enumerate() {
                            let t = (*written + k as i64) as f32 / 48000.0;
                            *s = 0.5 * (2.0 * std::f32::consts::PI * *freq * t).sin();
                        }
                    }
                    fr.set_pts(Some(*written));
                    *written += n as i64;
                    ae.send_frame(&fr).unwrap();
                    write_encoded(ae, Rational(1, 48000), *ost, ost_tb[*ost], &mut octx).unwrap();
                }
            }
        }
        ve.send_eof().unwrap();
        write_encoded(&mut ve, Rational(1, 25), 0, ost_tb[0], &mut octx).unwrap();
        for (ae, ost, ..) in aencs.iter_mut() {
            ae.send_eof().unwrap();
            write_encoded(ae, Rational(1, 48000), *ost, ost_tb[*ost], &mut octx).unwrap();
        }
        octx.write_trailer().unwrap();
    }

    /// Main tone frequency of an audio track between 0.5 s and `secs` - 0.5 s (zero crossings).
    fn tone_of(path: &Path, idx: usize, secs: f64) -> f64 {
        let mut r = AudioReader::open(path, idx, 48000, 1).unwrap();
        let (a, b) = (0.5, secs - 0.5);
        let mut prev = 0.0f32;
        let mut crossings = 0;
        while let Some((t, s)) = r.next_samples() {
            for (k, &x) in s.iter().enumerate() {
                let tk = t + k as f64 / 48000.0;
                if tk >= a && tk < b && (prev < 0.0) != (x < 0.0) {
                    crossings += 1;
                }
                prev = x;
            }
        }
        crossings as f64 / 2.0 / (b - a)
    }

    #[test]
    fn text_files_are_not_videos() {
        init();
        let dir = std::env::temp_dir().join(format!("vc_text_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let text = "Release info\r\n".repeat(200);
        for ext in ["nfo", "diz", "ans", "txt"] {
            let f = dir.join(format!("readme.{ext}"));
            std::fs::write(&f, &text).unwrap();
            let r = probe(&f);
            println!("{ext}: {:?}", r.as_ref().map(|i| i.duration));
            assert!(r.is_err(), ".{ext} must not open as a video");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audio_tracks() {
        let Ok(out_dir) = std::env::var("VC_TEST_OUT") else {
            eprintln!("VC_TEST_OUT not set - skipped");
            return;
        };
        init();
        let dir = PathBuf::from(out_dir);
        let src = dir.join("multi_audio.mkv");
        make_multi_audio(&src, 12.0);
        let info = probe(&src).unwrap();
        println!("tracks: {:?}, default {:?}", info.audio_tracks, info.default_audio);
        assert_eq!(info.audio_tracks.len(), 2);
        assert_eq!(info.audio_tracks[0].label, "eng · AAC stereo · Main");
        assert_eq!(info.audio_tracks[1].label, "cze · AAC mono · Commentary");
        let (t1, t2) = (info.audio_tracks[0].index, info.audio_tracks[1].index);
        // preview reader hears the right tone on each track
        let f1 = tone_of(&src, t1, 12.0);
        let f2 = tone_of(&src, t2, 12.0);
        println!("source: track 1 {f1:.0} Hz, track 2 {f2:.0} Hz");
        assert!((f1 - 440.0).abs() < 10.0 && (f2 - 1000.0).abs() < 20.0);

        for (mode, ext) in [(CutMode::Precise, "mp4"), (CutMode::Fast, "mkv")] {
            for (name, audio, want) in [("track1", Some(t1), Some(440.0)), ("track2", Some(t2), Some(1000.0)), ("silent", None, None)] {
                let out = dir.join(format!("multi_{name}_{}.{ext}", if mode == CutMode::Fast { "fast" } else { "precise" }));
                let job = ExportJob { src: src.clone(), out: out.clone(), segments: vec![(2.0, Some(6.0))], mode, duration: info.duration, audio };
                export(&job, &|_| {}, &AtomicBool::new(false)).unwrap_or_else(|e| panic!("{name}: {e}"));
                let o = probe(&out).unwrap();
                assert!(o.has_video, "{name}: picture lost");
                match want {
                    Some(hz) => {
                        assert_eq!(o.audio_tracks.len(), 1, "{name}: exactly the chosen track is saved");
                        let lang = if hz < 500.0 { "eng" } else { "cze" };
                        assert!(o.audio_tracks[0].label.starts_with(lang), "{name}: language tag kept");
                        let f = tone_of(&out, o.audio_tracks[0].index, o.duration);
                        println!("{name} ({}): {:.2} s, {} -> {f:.0} Hz", ext, o.duration, o.audio_tracks[0].label);
                        assert!((f - hz).abs() < hz * 0.03, "{name}: got {f} Hz, expected {hz}");
                    }
                    None => {
                        println!("{name} ({}): {:.2} s, no sound", ext, o.duration);
                        assert!(o.audio_tracks.is_empty(), "{name}: should have no sound");
                    }
                }
            }
        }
        // cutting out the middle keeps sound in sync length-wise
        let out = dir.join("multi_track2_remove.mp4");
        let job = ExportJob { src: src.clone(), out: out.clone(), segments: vec![(0.0, Some(2.0)), (10.0, None)], mode: CutMode::Precise, duration: info.duration, audio: Some(t2) };
        export(&job, &|_| {}, &AtomicBool::new(false)).unwrap();
        let o = probe(&out).unwrap();
        println!("remove middle, track 2: {:.2} s", o.duration);
        assert!((o.duration - 4.0).abs() < 0.15);
        assert!((tone_of(&out, o.audio_tracks[0].index, o.duration) - 1000.0).abs() < 30.0);
    }

    #[test]
    fn export_roundtrip() {
        let (Ok(src), Ok(out_dir)) = (std::env::var("VC_TEST_VIDEO"), std::env::var("VC_TEST_OUT")) else {
            eprintln!("VC_TEST_VIDEO / VC_TEST_OUT not set - skipped");
            return;
        };
        init();
        let src = PathBuf::from(src);
        let info = probe(&src).unwrap();
        println!("probe: {info:?}");
        let mut r = VideoReader::open(&src).unwrap();
        let img = r.frame_at(info.duration / 2.0, 640, 360).unwrap();
        println!("preview frame {}x{} ({} bytes)", img.w, img.h, img.data.len());
        assert_eq!(img.data.len(), img.w * img.h * 4);

        let a = (info.duration * 0.25).floor();
        let b = a + 7.0;
        let ext = src.extension().unwrap().to_string_lossy().to_string();
        let cases = [
            ("precise_keep", CutMode::Precise, vec![(a, Some(b))], "mp4".to_string(), 7.0),
            ("precise_remove", CutMode::Precise, vec![(0.0, Some(a)), (b, None)], "mp4".to_string(), info.duration - 7.0),
            ("fast_keep", CutMode::Fast, vec![(a, Some(b))], ext.clone(), 7.0),
            ("fast_remove", CutMode::Fast, vec![(0.0, Some(a)), (b, None)], ext.clone(), info.duration - 7.0),
        ];
        for (name, mode, segments, ext, expect) in cases {
            let out = PathBuf::from(&out_dir).join(format!("rust_{name}.{ext}"));
            let job = ExportJob { src: src.clone(), out: out.clone(), segments, mode, duration: info.duration, audio: info.default_audio };
            let t = std::time::Instant::now();
            export(&job, &|_| {}, &AtomicBool::new(false)).unwrap_or_else(|e| panic!("{name}: {e}"));
            let o = probe(&out).unwrap();
            println!(
                "{name}: {:.2} s (expected ~{expect:.2}), video={} audio={}, took {:.1} s",
                o.duration, o.has_video, o.has_audio, t.elapsed().as_secs_f64()
            );
            assert_eq!(o.has_video, info.has_video);
            assert_eq!(o.has_audio, info.has_audio);
            let tol = if mode == CutMode::Precise { 0.15 } else { 12.0 };
            assert!((o.duration - expect).abs() <= tol, "{name}: {} vs {expect}", o.duration);
        }
        // cancel removes the partial output
        let out = PathBuf::from(&out_dir).join("rust_cancelled.mp4");
        let job = ExportJob { src, out: out.clone(), segments: vec![(0.0, None)], mode: CutMode::Precise, duration: info.duration, audio: info.default_audio };
        let res = export(&job, &|_| {}, &AtomicBool::new(true));
        assert_eq!(res.unwrap_err(), CANCELLED);
        assert!(!out.exists());
        println!("cancel: ok, partial file removed");
    }
}

fn encode_audio_fifo(a: &mut AEnc, flush: bool, octx: &mut format::context::Output, ost_tb: &[Rational]) -> Result<(), String> {
    loop {
        let avail = a.fifo[0].len();
        let n = if avail >= a.frame_size { a.frame_size } else if flush && avail > 0 { avail } else { break };
        let mut fr = frame::Audio::new(Sample::F32(SampleType::Planar), n, ChannelLayout::STEREO);
        fr.set_rate(a.rate);
        for ch in 0..2 {
            let dst: &mut [f32] = fr.plane_mut(ch);
            dst[..n].copy_from_slice(&a.fifo[ch][..n]);
            a.fifo[ch].drain(..n);
        }
        fr.set_pts(Some(a.written));
        a.written += n as i64;
        a.enc.send_frame(&fr).map_err(err)?;
        let (tb, ost) = (Rational(1, a.rate as i32), a.ost);
        write_encoded(&mut a.enc, tb, ost, ost_tb[ost], octx)?;
    }
    Ok(())
}
