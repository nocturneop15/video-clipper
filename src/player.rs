//! Background thread that produces preview frames and plays the video with its sound.

use crate::media::{AudioReader, RgbaImage, VideoReader};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub enum Cmd {
    /// Open a file; `audio` is the stream index of the sound track to play (None = silent).
    Open { path: PathBuf, video: bool, audio: Option<usize> },
    /// Switch to another sound track of the open file (None = silent).
    SetAudio(Option<usize>),
    Frame { t: f64, w: u32, h: u32 },
    Play { t: f64, until: Option<f64>, w: u32, h: u32 },
    Stop,
}

pub enum Evt {
    Frame { t: f64, img: RgbaImage, playing: bool },
    /// Playback position of a file without picture.
    Pos { t: f64 },
    Ended { t: f64 },
}

/// The sound card output. Samples queued in `buf` are played; when it runs dry, silence.
struct AudioOut {
    stream: cpal::Stream,
    buf: Arc<Mutex<VecDeque<f32>>>,
    rate: u32,
    channels: u16,
}

impl AudioOut {
    fn new() -> Option<Self> {
        use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
        let dev = cpal::default_host().default_output_device()?;
        let cfg = dev.default_output_config().ok()?;
        let (rate, channels) = (cfg.sample_rate().0, cfg.channels());
        let sc: cpal::StreamConfig = cfg.config();
        let buf = Arc::new(Mutex::new(VecDeque::<f32>::new()));
        let b = buf.clone();
        let stream = match cfg.sample_format() {
            cpal::SampleFormat::F32 => dev.build_output_stream(
                &sc,
                move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                    let mut q = b.lock().unwrap();
                    for d in data {
                        *d = q.pop_front().unwrap_or(0.0);
                    }
                },
                |_| {},
                None,
            ),
            cpal::SampleFormat::I16 => dev.build_output_stream(
                &sc,
                move |data: &mut [i16], _: &cpal::OutputCallbackInfo| {
                    let mut q = b.lock().unwrap();
                    for d in data {
                        *d = (q.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0) * 32767.0) as i16;
                    }
                },
                |_| {},
                None,
            ),
            _ => return None,
        }
        .ok()?;
        let _ = stream.pause();
        Some(AudioOut { stream, buf, rate, channels })
    }

    fn start(&self) {
        use cpal::traits::StreamTrait;
        let _ = self.stream.play();
    }

    /// Stop the sound at once and forget what was queued.
    fn stop(&self) {
        use cpal::traits::StreamTrait;
        let _ = self.stream.pause();
        self.buf.lock().unwrap().clear();
    }

}

/// Keeps the sound card's queue filled from the audio track, between `from` and `until`.
struct Feeder<'a> {
    r: &'a mut AudioReader,
    buf: Arc<Mutex<VecDeque<f32>>>,
    /// None only in tests (no sound card)
    out: Option<&'a AudioOut>,
    from: f64,
    until: Option<f64>,
    done: bool,
}

impl Feeder<'_> {
    const AHEAD: f64 = 0.4; // seconds of sound queued in advance

    fn queued(&self) -> usize {
        self.buf.lock().unwrap().len()
    }

    fn start(&self) {
        if let Some(o) = self.out {
            o.start();
        }
    }

    fn stop(&self) {
        match self.out {
            Some(o) => o.stop(),
            None => self.buf.lock().unwrap().clear(),
        }
    }

    fn top_up(&mut self) {
        let rate = self.r.rate() as f64;
        let ch = self.r.channels() as usize;
        let want = (Self::AHEAD * rate) as usize * ch;
        while !self.done && self.queued() < want {
            let Some((st, s)) = self.r.next_samples() else {
                self.done = true;
                break;
            };
            let n = s.len() / ch;
            let k0 = (((self.from - st) * rate).ceil().max(0.0) as usize).min(n);
            let k1 = match self.until {
                Some(u) => {
                    if st >= u {
                        self.done = true;
                    }
                    (((u - st) * rate).floor().max(0.0) as usize).min(n)
                }
                None => n,
            };
            if k1 > k0 {
                self.buf.lock().unwrap().extend(&s[k0 * ch..k1 * ch]);
            }
        }
    }

    fn finished(&self) -> bool {
        self.done && self.queued() == 0
    }
}

pub fn spawn(ctx: egui::Context) -> (Sender<Cmd>, Receiver<Evt>) {
    let (ctx_tx, rx) = channel::<Cmd>();
    let (tx, evt_rx) = channel::<Evt>();
    thread::spawn(move || {
        let mut path: Option<PathBuf> = None;
        let mut reader: Option<VideoReader> = None;
        let mut audio: Option<AudioReader> = None;
        let mut audio_idx: Option<usize> = None;
        // the sound card is opened on first use (and only if there is something to play)
        let mut out: Option<Option<AudioOut>> = None;
        let mut pending: Option<Cmd> = None;
        loop {
            let mut cmd = match pending.take() {
                Some(c) => c,
                None => match rx.recv() {
                    Ok(c) => c,
                    Err(_) => return,
                },
            };
            // newest command wins; "Open" and "SetAudio" are always applied
            loop {
                match cmd {
                    Cmd::Open { path: p, video, audio: a } => {
                        reader = if video { VideoReader::open(&p).ok() } else { None };
                        path = Some(p);
                        audio_idx = a;
                        audio = None;
                        cmd = Cmd::Stop;
                    }
                    Cmd::SetAudio(a) => {
                        audio_idx = a;
                        audio = None;
                        cmd = Cmd::Stop;
                    }
                    _ => {}
                }
                match rx.try_recv() {
                    Ok(c) => cmd = c,
                    Err(_) => break,
                }
            }
            match cmd {
                Cmd::Frame { t, w, h } => {
                    let Some(r) = reader.as_mut() else { continue };
                    if let Some(img) = r.frame_at(t, w, h) {
                        if tx.send(Evt::Frame { t, img, playing: false }).is_err() {
                            return;
                        }
                        ctx.request_repaint();
                    }
                }
                Cmd::Play { t, until, w, h } => {
                    if let (Some(idx), Some(p)) = (audio_idx, path.as_ref()) {
                        if !matches!(out, Some(Some(_))) {
                            out = Some(AudioOut::new()); // (again, in case a sound device appeared)
                        }
                        if audio.is_none() {
                            if let Some(Some(o)) = out.as_ref() {
                                audio = AudioReader::open(p, idx, o.rate, o.channels).ok();
                            }
                        }
                    }
                    let snd = match (audio.as_mut(), out.as_ref().and_then(|o| o.as_ref())) {
                        (Some(a), Some(o)) => Some(Feeder { r: a, buf: o.buf.clone(), out: Some(o), from: t, until, done: false }),
                        _ => None,
                    };
                    if reader.is_none() && snd.is_none() {
                        let _ = tx.send(Evt::Ended { t });
                        ctx.request_repaint();
                        continue;
                    }
                    pending = play(reader.as_mut(), snd, t, until, w, h, &rx, &tx, &ctx);
                    if let Some(Some(o)) = out.as_ref() {
                        o.stop();
                    }
                }
                _ => {}
            }
        }
    });
    (ctx_tx, evt_rx)
}

fn ended(tx: &Sender<Evt>, ctx: &egui::Context, t: f64) -> Option<Cmd> {
    let _ = tx.send(Evt::Ended { t });
    ctx.request_repaint();
    None
}

#[allow(clippy::too_many_arguments)]
fn play(
    r: Option<&mut VideoReader>,
    mut snd: Option<Feeder>,
    t: f64,
    until: Option<f64>,
    w: u32,
    h: u32,
    rx: &Receiver<Cmd>,
    tx: &Sender<Evt>,
    ctx: &egui::Context,
) -> Option<Cmd> {
    if let Some(s) = snd.as_mut() {
        s.r.seek(t);
        s.stop();
        s.top_up();
    }
    let Some(r) = r else {
        // sound only: the clock is the wall clock from the moment the sound starts
        let s = snd.as_mut().unwrap();
        s.start();
        let t0 = Instant::now();
        loop {
            let now = t + t0.elapsed().as_secs_f64();
            if until.is_some_and(|u| now >= u) || s.finished() {
                return ended(tx, ctx, until.map_or(now, |u| now.min(u)));
            }
            if tx.send(Evt::Pos { t: now }).is_err() {
                return None;
            }
            ctx.request_repaint();
            let stop_at = Instant::now() + Duration::from_millis(40);
            while Instant::now() < stop_at {
                if let Ok(c) = rx.try_recv() {
                    return Some(c);
                }
                s.top_up();
                thread::sleep(Duration::from_millis(5));
            }
        }
    };
    r.seek(t);
    let fd = 1.0 / r.fps.max(1.0);
    let mut base: Option<(Instant, f64)> = None;
    let mut last = t;
    loop {
        if let Ok(c) = rx.try_recv() {
            return Some(c);
        }
        if let Some(s) = snd.as_mut() {
            s.top_up();
        }
        let Some((pts, f)) = r.next_frame() else {
            // picture ended; let the sound finish
            if let (Some(s), Some((t0, p0))) = (snd.as_mut(), base) {
                while !s.finished() {
                    if let Ok(c) = rx.try_recv() {
                        return Some(c);
                    }
                    s.top_up();
                    thread::sleep(Duration::from_millis(10));
                }
                last = last.max(p0 + t0.elapsed().as_secs_f64());
                if let Some(u) = until {
                    last = last.min(u);
                }
            }
            return ended(tx, ctx, last);
        };
        if pts < t - fd * 0.5 {
            continue;
        }
        if let Some(u) = until {
            if pts >= u {
                return ended(tx, ctx, u);
            }
        }
        last = pts;
        let (t0, p0) = *base.get_or_insert_with(|| {
            // sound starts together with the first picture; the sound queue begins at `t`
            if let Some(s) = snd.as_ref() {
                s.start();
            }
            (Instant::now(), t)
        });
        let due = t0 + Duration::from_secs_f64((pts - p0).max(0.0));
        if Instant::now() > due + Duration::from_secs_f64(fd * 1.5) {
            continue; // running late: skip this frame
        }
        while Instant::now() < due {
            if let Ok(c) = rx.try_recv() {
                return Some(c);
            }
            if let Some(s) = snd.as_mut() {
                s.top_up();
            }
            let left = due.saturating_duration_since(Instant::now());
            thread::sleep(left.min(Duration::from_millis(5)));
        }
        if let Some(img) = r.to_rgba(&f, w, h) {
            if tx.send(Evt::Frame { t: pts, img, playing: true }).is_err() {
                return None;
            }
            ctx.request_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fills the sound queue from a track for a time range (no sound card needed, nothing audible),
    /// and opens the sound card if there is one.
    /// Run with: VC_TEST_VIDEO=<file with sound> cargo test --release sound_output -- --nocapture
    #[test]
    fn sound_output() {
        let Ok(src) = std::env::var("VC_TEST_VIDEO") else { return };
        crate::media::init();
        let src = std::path::Path::new(&src);
        let info = crate::media::probe(src).unwrap();
        let idx = info.default_audio.expect("test file needs sound");
        let (rate, ch) = (48000u32, 2u16);
        let mut r = AudioReader::open(src, idx, rate, ch).unwrap();
        r.seek(2.0);
        let buf = Arc::new(Mutex::new(VecDeque::new()));
        let mut f = Feeder { r: &mut r, buf: buf.clone(), out: None, from: 2.0, until: Some(2.3), done: false };
        f.top_up();
        let n = f.queued();
        let want = (0.3 * rate as f64) as usize * ch as usize;
        println!("queued {n} samples for 0.3 s (expected ~{want})");
        assert!(f.done, "range end reached");
        assert!((n as i64 - want as i64).abs() <= (0.005 * rate as f64) as i64 * ch as i64, "{n} vs {want}");
        assert!(buf.lock().unwrap().iter().any(|x| x.abs() > 0.1), "sound is not silent");
        f.stop();
        assert_eq!(f.queued(), 0);
        // whole track from 0, no end: fills AHEAD seconds and no more
        r.seek(0.0);
        let mut f = Feeder { r: &mut r, buf, out: None, from: 0.0, until: None, done: false };
        f.top_up();
        let n = f.queued() as f64 / ch as f64 / rate as f64;
        println!("queued {n:.2} s ahead");
        assert!(n >= Feeder::AHEAD && n < Feeder::AHEAD + 0.1);
        match AudioOut::new() {
            Some(o) => println!("sound card: {} Hz, {} channels", o.rate, o.channels),
            None => println!("no sound card connected - preview would play silently"),
        }
    }
}
