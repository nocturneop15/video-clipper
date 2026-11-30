//! Background thread that produces preview frames and plays video (without sound).

use crate::media::{RgbaImage, VideoReader};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

pub enum Cmd {
    Open(PathBuf),
    Frame { t: f64, w: u32, h: u32 },
    Play { t: f64, until: Option<f64>, w: u32, h: u32 },
    Stop,
}

pub enum Evt {
    Frame { t: f64, img: RgbaImage, playing: bool },
    Ended { t: f64 },
}

pub fn spawn(ctx: egui::Context) -> (Sender<Cmd>, Receiver<Evt>) {
    let (ctx_tx, rx) = channel::<Cmd>();
    let (tx, evt_rx) = channel::<Evt>();
    thread::spawn(move || {
        let mut reader: Option<VideoReader> = None;
        let mut pending: Option<Cmd> = None;
        loop {
            let mut cmd = match pending.take() {
                Some(c) => c,
                None => match rx.recv() {
                    Ok(c) => c,
                    Err(_) => return,
                },
            };
            // newest command wins; "Open" is always applied
            loop {
                if let Cmd::Open(p) = &cmd {
                    reader = VideoReader::open(p).ok();
                    cmd = Cmd::Stop;
                }
                match rx.try_recv() {
                    Ok(c) => cmd = c,
                    Err(_) => break,
                }
            }
            let Some(r) = reader.as_mut() else { continue };
            match cmd {
                Cmd::Frame { t, w, h } => {
                    if let Some(img) = r.frame_at(t, w, h) {
                        if tx.send(Evt::Frame { t, img, playing: false }).is_err() {
                            return;
                        }
                        ctx.request_repaint();
                    }
                }
                Cmd::Play { t, until, w, h } => {
                    pending = play(r, t, until, w, h, &rx, &tx, &ctx);
                }
                _ => {}
            }
        }
    });
    (ctx_tx, evt_rx)
}

#[allow(clippy::too_many_arguments)]
fn play(
    r: &mut VideoReader,
    t: f64,
    until: Option<f64>,
    w: u32,
    h: u32,
    rx: &Receiver<Cmd>,
    tx: &Sender<Evt>,
    ctx: &egui::Context,
) -> Option<Cmd> {
    r.seek(t);
    let fd = 1.0 / r.fps.max(1.0);
    let mut base: Option<(Instant, f64)> = None;
    let mut last = t;
    loop {
        if let Ok(c) = rx.try_recv() {
            return Some(c);
        }
        let Some((pts, f)) = r.next_frame() else {
            let _ = tx.send(Evt::Ended { t: last });
            ctx.request_repaint();
            return None;
        };
        if pts < t - fd * 0.5 {
            continue;
        }
        if let Some(u) = until {
            if pts >= u {
                let _ = tx.send(Evt::Ended { t: u });
                ctx.request_repaint();
                return None;
            }
        }
        last = pts;
        let (t0, p0) = *base.get_or_insert((Instant::now(), pts));
        let due = t0 + Duration::from_secs_f64((pts - p0).max(0.0));
        if Instant::now() > due + Duration::from_secs_f64(fd * 1.5) {
            continue; // running late: skip this frame
        }
        while Instant::now() < due {
            if let Ok(c) = rx.try_recv() {
                return Some(c);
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
