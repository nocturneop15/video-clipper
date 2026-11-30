"""
Video Clipper - a simple video cutting tool for beginners.

Built only with open-source parts:
  * Python + Tkinter (PSF / BSD-style licenses)
  * FFmpeg (GPL build) - does all the decoding / cutting / encoding

Workflow for the user:
  1. Open a video (button, drag & drop, or drop a file on the .exe).
  2. Move through the video, mark START and END of a part.
  3. Either save that part as a new file, or remove it and save the rest.

Translations live in lang/<code>.json (see README). A "lang" folder next to
the .exe overrides / extends the translations built into the .exe.
"""

import glob
import json
import os
import queue
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import tkinter as tk
from tkinter import filedialog, messagebox, ttk

APP_NAME = "Video Clipper"
APP_VERSION = "1.1.0"
GITHUB_REPO = "nocturneop15/video-clipper"  # owner/name of the GitHub repository with releases
VIDEO_PATTERNS = "*.mp4 *.mkv *.mov *.avi *.webm *.m4v *.wmv *.flv *.mpg *.mpeg *.ts *.mts *.m2ts *.3gp"
NO_WINDOW = 0x08000000 if os.name == "nt" else 0  # CREATE_NO_WINDOW


# --------------------------------------------------------------------------- #
#  Paths, settings and translations
# --------------------------------------------------------------------------- #
def app_dir():
    """Folder of the .exe (frozen) or of this script."""
    if getattr(sys, "frozen", False):
        return os.path.dirname(os.path.abspath(sys.executable))
    return os.path.dirname(os.path.abspath(__file__))


def bundle_dir():
    """Folder with files bundled inside the .exe (or the script folder)."""
    return getattr(sys, "_MEIPASS", app_dir())


def find_ffmpeg():
    exe = "ffmpeg.exe" if os.name == "nt" else "ffmpeg"
    for base in (bundle_dir(), app_dir()):
        p = os.path.join(base, exe)
        if os.path.isfile(p):
            return p
    return shutil.which("ffmpeg")


def settings_path():
    base = os.environ.get("APPDATA") or os.path.expanduser("~")
    return os.path.join(base, "VideoClipper", "settings.json")


def load_settings():
    try:
        with open(settings_path(), encoding="utf-8") as f:
            return json.load(f)
    except Exception:
        return {}


def save_settings(data):
    try:
        os.makedirs(os.path.dirname(settings_path()), exist_ok=True)
        with open(settings_path(), "w", encoding="utf-8") as f:
            json.dump(data, f, indent=2)
    except Exception:
        pass


def system_language():
    """Two-letter code of the OS user-interface language, e.g. 'cs'."""
    try:
        if os.name == "nt":
            import ctypes
            import locale
            lid = ctypes.windll.kernel32.GetUserDefaultUILanguage()
            name = locale.windows_locale.get(lid, "")
            if name:
                return name.split("_")[0].lower()
        import locale
        loc = locale.getlocale()[0] or ""
        return loc.split("_")[0].lower()
    except Exception:
        return "en"


class I18n:
    """Loads lang/*.json. English is the base; other languages fall back to it."""

    BASE = "en"

    def __init__(self):
        self.langs = {}
        dirs = [os.path.join(bundle_dir(), "lang"), os.path.join(app_dir(), "lang")]
        seen = set()
        for d in dirs:
            d = os.path.normcase(os.path.abspath(d))
            if d in seen:
                continue
            seen.add(d)
            for f in sorted(glob.glob(os.path.join(d, "*.json"))):
                code = os.path.splitext(os.path.basename(f))[0].lower()
                try:
                    with open(f, encoding="utf-8-sig") as fh:
                        data = json.load(fh)
                except Exception as e:
                    print(f"Cannot read translation {f}: {e}", file=sys.stderr)
                    continue
                if isinstance(data, dict):
                    self.langs.setdefault(code, {}).update(
                        {k: v for k, v in data.items() if isinstance(v, str)})
        self.langs.setdefault(self.BASE, {})
        self.code = self.BASE

    def available(self):
        """[(code, display name)] sorted by display name."""
        items = [(c, d.get("_language_name", c)) for c, d in self.langs.items()]
        return sorted(items, key=lambda x: x[1].lower())

    def set(self, code):
        self.code = code if code in self.langs else self.BASE

    def __call__(self, key, **kw):
        s = self.langs.get(self.code, {}).get(key)
        if s is None:
            s = self.langs[self.BASE].get(key, key)
        if kw:
            try:
                s = s.format(**kw)
            except (KeyError, IndexError, ValueError):
                pass
        return s


T = I18n()


# --------------------------------------------------------------------------- #
#  Update check (GitHub releases)
# --------------------------------------------------------------------------- #
def version_tuple(v):
    """'v1.2.3' -> (1, 2, 3); ignores anything that is not a number."""
    nums = re.findall(r"\d+", v.split("-")[0])
    t = tuple(int(n) for n in nums[:4])
    return t + (0,) * (3 - len(t)) if len(t) < 3 else t


def latest_release(timeout=10):
    """Return (tag, page_url) of the newest published GitHub release."""
    import urllib.request
    req = urllib.request.Request(
        f"https://api.github.com/repos/{GITHUB_REPO}/releases/latest",
        headers={"Accept": "application/vnd.github+json",
                 "User-Agent": f"VideoClipper/{APP_VERSION}"})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        data = json.loads(r.read().decode("utf-8"))
    return data["tag_name"], data.get("html_url") or f"https://github.com/{GITHUB_REPO}/releases/latest"


def is_newer(tag, current=APP_VERSION):
    return version_tuple(tag) > version_tuple(current)


# --------------------------------------------------------------------------- #
#  Helpers
# --------------------------------------------------------------------------- #
def fmt_time(t):
    if t is None:
        return "--:--:--.---"
    t = max(0.0, t)
    ms = int(round(t * 1000))
    h, ms = divmod(ms, 3600_000)
    m, ms = divmod(ms, 60_000)
    s, ms = divmod(ms, 1000)
    return f"{h:02d}:{m:02d}:{s:02d}.{ms:03d}"


def parse_time(text):
    """Accepts '83.5', '1:23.5', '00:01:23.500', '1:02:03'. Returns seconds or None."""
    text = text.strip().replace(",", ".")
    if not text:
        return None
    try:
        parts = [float(p) for p in text.split(":")]
    except ValueError:
        return None
    if len(parts) > 3 or any(p < 0 for p in parts):
        return None
    total = 0.0
    for p in parts:
        total = total * 60 + p
    return total


def run_hidden(cmd, **kw):
    return subprocess.run(cmd, creationflags=NO_WINDOW, **kw)


def popen_hidden(cmd, **kw):
    return subprocess.Popen(cmd, creationflags=NO_WINDOW, **kw)


class MediaInfo:
    def __init__(self, path, duration, width, height, fps, has_video, has_audio):
        self.path = path
        self.duration = duration
        self.width = width
        self.height = height
        self.fps = fps
        self.has_video = has_video
        self.has_audio = has_audio


def probe(ffmpeg, path):
    """Read basic info by parsing `ffmpeg -i` output (no ffprobe needed)."""
    r = run_hidden([ffmpeg, "-hide_banner", "-i", path],
                   stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    out = r.stderr.decode("utf-8", errors="replace")
    m = re.search(r"Duration:\s*(\d+):(\d+):(\d+(?:\.\d+)?)", out)
    if not m:
        last = out.strip().splitlines()[-1] if out.strip() else ""
        raise ValueError(T("err_not_video") + "\n\n" + last)
    duration = int(m.group(1)) * 3600 + int(m.group(2)) * 60 + float(m.group(3))
    width = height = None
    fps = 25.0
    has_video = False
    for line in out.splitlines():
        if "Stream #" in line and "Video:" in line and "attached pic" not in line:
            has_video = True
            sm = re.search(r",\s*(\d{2,5})x(\d{2,5})", line)
            if sm:
                width, height = int(sm.group(1)), int(sm.group(2))
            fm = re.search(r"(\d+(?:\.\d+)?)\s*fps", line) or re.search(r"(\d+(?:\.\d+)?)\s*tbr", line)
            if fm:
                try:
                    f = float(fm.group(1))
                    if 1 <= f <= 240:
                        fps = f
                except ValueError:
                    pass
            break
    has_audio = bool(re.search(r"Stream #.*Audio:", out))
    if duration <= 0:
        raise ValueError(T("err_no_duration"))
    return MediaInfo(path, duration, width, height, fps, has_video, has_audio)


def read_ppm(stream):
    """Read one binary PPM image from a pipe. Returns full PPM bytes or None at EOF."""
    magic = stream.readline()
    if not magic or magic.strip() != b"P6":
        return None
    dims = stream.readline()
    while dims.startswith(b"#"):
        dims = stream.readline()
    maxval = stream.readline()
    try:
        w, h = (int(x) for x in dims.split())
    except ValueError:
        return None
    data = stream.read(w * h * 3)
    if len(data) < w * h * 3:
        return None
    return b"P6\n%d %d\n" % (w, h) + maxval + data


# --------------------------------------------------------------------------- #
#  Background workers
# --------------------------------------------------------------------------- #
class FrameGrabber(threading.Thread):
    """Grabs single still frames for the preview; always serves the newest request."""

    def __init__(self, ffmpeg, ui_queue):
        super().__init__(daemon=True)
        self.ffmpeg = ffmpeg
        self.ui_queue = ui_queue
        self.cond = threading.Condition()
        self.pending = None

    def request(self, path, t, w, h, token):
        with self.cond:
            self.pending = (path, t, w, h, token)
            self.cond.notify()

    def run(self):
        while True:
            with self.cond:
                while self.pending is None:
                    self.cond.wait()
                path, t, w, h, token = self.pending
                self.pending = None
            img = self._grab(path, t, w, h)
            if img is None and t > 0.5:
                img = self._grab(path, max(0.0, t - 1.0), w, h)
            if img is not None:
                self.ui_queue.put(("frame", token, img))

    def _grab(self, path, t, w, h):
        cmd = [self.ffmpeg, "-hide_banner", "-loglevel", "error", "-nostdin",
               "-ss", f"{t:.3f}", "-i", path, "-frames:v", "1", "-an", "-sn",
               "-vf", f"scale={w}:{h}:force_original_aspect_ratio=decrease:flags=bilinear",
               "-f", "image2pipe", "-vcodec", "ppm", "pipe:1"]
        try:
            r = run_hidden(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=30)
        except Exception:
            return None
        return r.stdout if r.stdout.startswith(b"P6") else None


class Player:
    """Plays video (without sound) by streaming PPM frames from ffmpeg."""

    def __init__(self, ffmpeg):
        self.ffmpeg = ffmpeg
        self.proc = None
        self.frames = queue.Queue(maxsize=8)
        self.stop_flag = threading.Event()

    def start(self, path, t, fps, w, h):
        self.stop()
        self.stop_flag = threading.Event()
        self.frames = queue.Queue(maxsize=8)
        cmd = [self.ffmpeg, "-hide_banner", "-loglevel", "error", "-nostdin",
               "-ss", f"{t:.3f}", "-i", path, "-an", "-sn",
               "-vf", f"fps={fps},scale={w}:{h}:force_original_aspect_ratio=decrease:flags=fast_bilinear",
               "-f", "image2pipe", "-vcodec", "ppm", "pipe:1"]
        self.proc = popen_hidden(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                 stdin=subprocess.DEVNULL, bufsize=1024 * 1024)
        threading.Thread(target=self._reader, args=(self.proc, self.frames, self.stop_flag),
                         daemon=True).start()

    @staticmethod
    def _reader(proc, q, flag):
        try:
            while not flag.is_set():
                img = read_ppm(proc.stdout)
                if img is None:
                    break
                while not flag.is_set():
                    try:
                        q.put(img, timeout=0.1)
                        break
                    except queue.Full:
                        continue
        except Exception:
            pass
        finally:
            while not flag.is_set():
                try:
                    q.put(None, timeout=0.1)  # end-of-stream marker
                    break
                except queue.Full:
                    continue

    def stop(self):
        self.stop_flag.set()
        if self.proc is not None:
            try:
                self.proc.kill()
            except Exception:
                pass
            self.proc = None


class ExportJob(threading.Thread):
    """Runs a list of ffmpeg commands, reporting progress to the UI queue."""

    def __init__(self, steps, ui_queue, output, cleanup_dir=None):
        super().__init__(daemon=True)
        self.steps = steps            # list of (cmd, expected_seconds_or_None, label)
        self.ui_queue = ui_queue
        self.output = output
        self.cleanup_dir = cleanup_dir
        self.proc = None
        self.cancelled = False

    def cancel(self):
        self.cancelled = True
        if self.proc is not None:
            try:
                self.proc.kill()
            except Exception:
                pass

    def run(self):
        error = None
        try:
            n = len(self.steps)
            for i, (cmd, expected, label) in enumerate(self.steps):
                if self.cancelled:
                    break
                self.ui_queue.put(("progress", i / n * 100, label, expected is None))
                with tempfile.TemporaryFile() as errf:
                    self.proc = popen_hidden(cmd, stdout=subprocess.PIPE, stderr=errf,
                                             stdin=subprocess.DEVNULL)
                    for raw in self.proc.stdout:
                        line = raw.decode("utf-8", errors="replace").strip()
                        if expected and line.startswith("out_time_us="):
                            try:
                                done = int(line.split("=", 1)[1]) / 1e6
                            except ValueError:
                                continue
                            frac = min(1.0, max(0.0, done / expected))
                            self.ui_queue.put(("progress", (i + frac) / n * 100, label, False))
                    rc = self.proc.wait()
                    if self.cancelled:
                        break
                    if rc != 0:
                        errf.seek(0)
                        msg = errf.read().decode("utf-8", errors="replace").strip()
                        error = msg[-1500:] or T("err_ffmpeg_exit", code=rc)
                        break
        except Exception as e:  # pragma: no cover
            error = str(e)
        finally:
            if self.cleanup_dir:
                shutil.rmtree(self.cleanup_dir, ignore_errors=True)
        if (self.cancelled or error) and os.path.exists(self.output):
            try:
                os.remove(self.output)
            except OSError:
                pass
        if self.cancelled:
            self.ui_queue.put(("done", "cancelled", None))
        elif error:
            self.ui_queue.put(("done", "error", error))
        else:
            self.ui_queue.put(("done", "ok", self.output))


# --------------------------------------------------------------------------- #
#  Drag & drop (Windows WM_DROPFILES)
# --------------------------------------------------------------------------- #
class FileDropTarget:
    """Accepts files dragged from Explorer onto a window.

    The window procedure runs inside Tk's event processing, where calling back
    into Tkinter is not allowed (it crashes the interpreter). So the hook only
    puts the first dropped path into a queue; the UI loop picks it up.
    """

    WM_DROPFILES = 0x0233
    GWLP_WNDPROC = -4

    def __init__(self, hwnd, out_queue):
        import ctypes
        from ctypes import wintypes
        self.q = out_queue
        u32, sh32 = ctypes.windll.user32, ctypes.windll.shell32
        LRESULT = ctypes.c_ssize_t
        self.WNDPROC = ctypes.WINFUNCTYPE(LRESULT, wintypes.HWND, wintypes.UINT,
                                          wintypes.WPARAM, wintypes.LPARAM)
        u32.SetWindowLongPtrW.restype = ctypes.c_void_p
        u32.SetWindowLongPtrW.argtypes = [wintypes.HWND, ctypes.c_int, ctypes.c_void_p]
        u32.CallWindowProcW.restype = LRESULT
        u32.CallWindowProcW.argtypes = [ctypes.c_void_p, wintypes.HWND, wintypes.UINT,
                                        wintypes.WPARAM, wintypes.LPARAM]
        sh32.DragQueryFileW.restype = wintypes.UINT
        sh32.DragQueryFileW.argtypes = [ctypes.c_void_p, wintypes.UINT, wintypes.LPWSTR, wintypes.UINT]
        sh32.DragFinish.argtypes = [ctypes.c_void_p]
        sh32.DragAcceptFiles.argtypes = [wintypes.HWND, wintypes.BOOL]
        self.ctypes, self.u32, self.sh32 = ctypes, u32, sh32

        self._proc = self.WNDPROC(self._wndproc)  # keep a reference (no GC)
        sh32.DragAcceptFiles(hwnd, True)
        self.old = u32.SetWindowLongPtrW(hwnd, self.GWLP_WNDPROC,
                                         self.ctypes.cast(self._proc, ctypes.c_void_p))
        if not self.old:
            raise OSError("SetWindowLongPtrW failed")

    def _wndproc(self, hwnd, msg, wp, lp):
        if msg == self.WM_DROPFILES:
            try:
                n = self.sh32.DragQueryFileW(wp, 0xFFFFFFFF, None, 0)
                if n:
                    ln = self.sh32.DragQueryFileW(wp, 0, None, 0)
                    buf = self.ctypes.create_unicode_buffer(ln + 1)
                    self.sh32.DragQueryFileW(wp, 0, buf, ln + 1)
                    self.q.put(buf.value)
            except Exception:
                pass
            finally:
                self.sh32.DragFinish(wp)
            return 0
        return self.u32.CallWindowProcW(self.old, hwnd, msg, wp, lp)


# --------------------------------------------------------------------------- #
#  Timeline widget
# --------------------------------------------------------------------------- #
class Timeline(tk.Canvas):
    M = 14  # side margin in px

    def __init__(self, master, app, **kw):
        super().__init__(master, height=64, highlightthickness=0, bg=app.colors["panel"],
                         cursor="hand2", **kw)
        self.app = app
        self.drag = None
        self.bind("<Configure>", lambda e: self.redraw())
        self.bind("<ButtonPress-1>", self.on_press)
        self.bind("<B1-Motion>", self.on_drag)
        self.bind("<ButtonRelease-1>", self.on_release)
        self.bind("<Motion>", self.on_motion)

    def t2x(self, t):
        d = self.app.duration or 1
        w = self.winfo_width() - 2 * self.M
        return self.M + (t / d) * w

    def x2t(self, x):
        d = self.app.duration or 0
        w = max(1, self.winfo_width() - 2 * self.M)
        return min(d, max(0.0, (x - self.M) / w * d))

    def redraw(self):
        c = self.app.colors
        self.delete("all")
        W = self.winfo_width()
        top, bot = 22, 50
        self.create_rectangle(self.M, top, W - self.M, bot, fill=c["track"], outline="")
        if not self.app.duration:
            self.create_text(W / 2, (top + bot) / 2, text=T("timeline_empty"),
                             fill=c["muted"], font=("Segoe UI", 9))
            return
        a, b = self.app.sel_start, self.app.sel_end
        xa, xb = self.t2x(a), self.t2x(b)
        self.create_rectangle(xa, top, xb, bot, fill=c["sel"], outline="")
        # start marker
        self.create_line(xa, top - 4, xa, bot + 4, fill=c["start"], width=3)
        self.create_polygon(xa, top - 4, xa + 12, top - 4, xa, top + 8, fill=c["start"], outline="")
        self.create_text(xa + 2, 8, text=T("tl_start"), anchor="w", fill=c["start"],
                         font=("Segoe UI", 8, "bold"))
        # end marker
        self.create_line(xb, top - 4, xb, bot + 4, fill=c["end"], width=3)
        self.create_polygon(xb, top - 4, xb - 12, top - 4, xb, top + 8, fill=c["end"], outline="")
        self.create_text(xb - 2, 8, text=T("tl_end"), anchor="e", fill=c["end"],
                         font=("Segoe UI", 8, "bold"))
        # playhead
        xp = self.t2x(self.app.pos)
        self.create_line(xp, top - 2, xp, bot + 2, fill=c["head"], width=2)
        self.create_polygon(xp - 6, bot + 10, xp + 6, bot + 10, xp, bot + 2, fill=c["head"], outline="")
        # end labels
        self.create_text(self.M, bot + 8, text="0:00", anchor="w", fill=c["muted"], font=("Segoe UI", 8))
        self.create_text(W - self.M, bot + 8, text=fmt_time(self.app.duration)[:8], anchor="e",
                         fill=c["muted"], font=("Segoe UI", 8))

    def _hit(self, x):
        if not self.app.duration:
            return None
        xa, xb = self.t2x(self.app.sel_start), self.t2x(self.app.sel_end)
        da, db = abs(x - xa), abs(x - xb)
        if min(da, db) <= 8:
            return "start" if da < db or (da == db and x < xa) else "end"
        return None

    def on_motion(self, e):
        self.config(cursor="sb_h_double_arrow" if self._hit(e.x) else "hand2")

    def on_press(self, e):
        if not self.app.duration:
            self.app.open_dialog()
            return
        self.drag = self._hit(e.x) or "head"
        self.on_drag(e)

    def on_drag(self, e):
        if not self.drag:
            return
        t = self.x2t(e.x)
        if self.drag == "start":
            self.app.set_start(t, seek=True)
        elif self.drag == "end":
            self.app.set_end(t, seek=True)
        else:
            self.app.seek(t)

    def on_release(self, e):
        self.drag = None


# --------------------------------------------------------------------------- #
#  Main application
# --------------------------------------------------------------------------- #
class App:
    def __init__(self, root, ffmpeg, settings, initial_file=None):
        self.root = root
        self.ffmpeg = ffmpeg
        self.settings = settings
        self.info = None
        self.duration = 0.0
        self.pos = 0.0
        self.sel_start = 0.0
        self.sel_end = 0.0
        self.ui_queue = queue.Queue()
        self.dropped_files = queue.Queue()
        self.frame_token = 0
        self.photo = None
        self.playing = False
        self.play_until = None
        self.play_t0 = None
        self.play_pos0 = 0.0
        self.play_shown = 0
        self.play_fps = 25
        self.job = None
        self.update_info = None   # (tag, url) when a newer release exists
        self.update_dismissed = False
        self.outer = None
        self._resize_after = None
        self.colors = dict(bg="#f3f4f6", panel="#ffffff", track="#d9dde3", sel="#bcd8ff",
                           start="#1a9b4b", end="#d9480f", head="#e03131", muted="#6b7280",
                           text="#111827")
        # variables that survive a UI rebuild (language switch)
        self.mode = tk.StringVar(value="precise")
        self.start_var = tk.StringVar(value=fmt_time(0))
        self.end_var = tk.StringVar(value=fmt_time(0))

        self.grabber = FrameGrabber(ffmpeg, self.ui_queue)
        self.grabber.start()
        self.player = Player(ffmpeg)

        self._setup_styles()
        self._build_ui()
        self._bind_keys()
        self._after_build()
        self.root.after(30, self._poll)
        self._enable_drag_drop()
        if initial_file:
            self.root.after(200, lambda: self.load(initial_file))
        if self.settings.get("check_updates", True):
            self.root.after(1500, lambda: self.check_updates(manual=False))

    # ---------------- UI construction ---------------- #
    def _setup_styles(self):
        c = self.colors
        self.root.configure(bg=c["bg"])
        self.root.minsize(760, 600)
        st = ttk.Style()
        st.configure("TFrame", background=c["bg"])
        st.configure("TLabel", background=c["bg"], foreground=c["text"], font=("Segoe UI", 10))
        st.configure("Muted.TLabel", foreground=c["muted"], font=("Segoe UI", 9))
        st.configure("Time.TLabel", font=("Consolas", 12, "bold"))
        st.configure("File.TLabel", font=("Segoe UI", 10, "bold"))
        st.configure("TButton", font=("Segoe UI", 10), padding=(8, 4))
        st.configure("Big.TButton", font=("Segoe UI", 11, "bold"), padding=(14, 10))
        st.configure("TLabelframe", background=c["bg"])
        st.configure("TLabelframe.Label", background=c["bg"], foreground=c["text"],
                     font=("Segoe UI", 10, "bold"))
        st.configure("TRadiobutton", background=c["bg"], font=("Segoe UI", 10))

    def _build_ui(self):
        self.outer = outer = ttk.Frame(self.root, padding=12)
        outer.pack(fill="both", expand=True)

        # --- top bar
        top = ttk.Frame(outer)
        top.pack(fill="x")
        ttk.Button(top, text=T("open_btn"), command=self.open_dialog).pack(side="left")
        self.file_lbl = ttk.Label(top, text=T("no_file"), style="File.TLabel")
        self.file_lbl.pack(side="left", padx=12)
        ttk.Button(top, text=T("help_btn"), command=self.show_help).pack(side="right")
        ttk.Button(top, text=T("upd_check_btn"),
                   command=lambda: self.check_updates(manual=True)).pack(side="right", padx=(0, 6))
        self._langs = T.available()
        names = [n for _, n in self._langs]
        self.lang_box = ttk.Combobox(top, values=names, state="readonly", width=12)
        cur = next((n for c, n in self._langs if c == T.code), names[0] if names else "")
        self.lang_box.set(cur)
        self.lang_box.bind("<<ComboboxSelected>>", self._on_lang_selected)
        self.lang_box.pack(side="right", padx=(0, 8))
        ttk.Label(top, text="🌐").pack(side="right", padx=(0, 4))
        self.top_bar = top

        # --- update banner (shown only when a newer release exists)
        self.banner = tk.Frame(outer, bg="#fff4cc", highlightthickness=1, highlightbackground="#e9c46a")
        self.banner_lbl = tk.Label(self.banner, bg="#fff4cc", fg="#5c4400", font=("Segoe UI", 10, "bold"))
        self.banner_lbl.pack(side="left", padx=10, pady=6)
        ttk.Button(self.banner, text=T("upd_later"), command=self._dismiss_update).pack(side="right", padx=6)
        ttk.Button(self.banner, text=T("upd_download"), command=self._open_update).pack(side="right")

        # --- preview
        self.preview = tk.Label(outer, bg="#000000", fg="#9ca3af", cursor="hand2",
                                text=T("preview_empty"), font=("Segoe UI", 12))
        self.preview.pack(fill="both", expand=True, pady=(10, 6))
        self.preview.bind("<Button-1>", lambda e: (self.open_dialog() if not self.info else self.toggle_play()))
        self.preview.bind("<Configure>", self._on_preview_resize)

        # --- timeline
        self.timeline = Timeline(outer, self)
        self.timeline.pack(fill="x")

        # --- transport
        tr = ttk.Frame(outer)
        tr.pack(fill="x", pady=(6, 4))
        self.nav_buttons = []
        for key, cmd in [("nav_back10", lambda: self.step(-10)), ("nav_back1", lambda: self.step(-1)),
                         ("nav_frame_back", lambda: self.step_frame(-1))]:
            b = ttk.Button(tr, text=T(key), command=cmd)
            b.pack(side="left", padx=2)
            self.nav_buttons.append(b)
        self.play_btn = ttk.Button(tr, text=T("play"), command=self.toggle_play, width=12)
        self.play_btn.pack(side="left", padx=6)
        self.nav_buttons.append(self.play_btn)
        for key, cmd in [("nav_frame_fwd", lambda: self.step_frame(1)), ("nav_fwd1", lambda: self.step(1)),
                         ("nav_fwd10", lambda: self.step(10))]:
            b = ttk.Button(tr, text=T(key), command=cmd)
            b.pack(side="left", padx=2)
            self.nav_buttons.append(b)
        self.time_lbl = ttk.Label(tr, text=f"{fmt_time(0)} / {fmt_time(0)}", style="Time.TLabel")
        self.time_lbl.pack(side="right")

        # --- step 1: choose part
        f1 = ttk.LabelFrame(outer, text=T("step1"), padding=10)
        f1.pack(fill="x", pady=(8, 4))
        row = ttk.Frame(f1)
        row.pack(fill="x")
        self.btn_set_start = ttk.Button(row, text=T("set_start"), command=lambda: self.set_start(self.pos))
        self.btn_set_start.pack(side="left")
        self.start_entry = ttk.Entry(row, textvariable=self.start_var, width=13, font=("Consolas", 11),
                                     justify="center")
        self.start_entry.pack(side="left", padx=(8, 2))
        self.start_entry.bind("<Return>", lambda e: self._entry_commit("start"))
        self.start_entry.bind("<FocusOut>", lambda e: self._entry_commit("start"))
        self.btn_go_start = ttk.Button(row, text=T("go"), width=6, command=lambda: self.seek(self.sel_start))
        self.btn_go_start.pack(side="left")

        self.btn_go_end = ttk.Button(row, text=T("go"), width=6, command=lambda: self.seek(self.sel_end))
        self.btn_go_end.pack(side="right")
        self.end_entry = ttk.Entry(row, textvariable=self.end_var, width=13, font=("Consolas", 11),
                                   justify="center")
        self.end_entry.pack(side="right", padx=(8, 2))
        self.end_entry.bind("<Return>", lambda e: self._entry_commit("end"))
        self.end_entry.bind("<FocusOut>", lambda e: self._entry_commit("end"))
        self.btn_set_end = ttk.Button(row, text=T("set_end"), command=lambda: self.set_end(self.pos))
        self.btn_set_end.pack(side="right")

        row2 = ttk.Frame(f1)
        row2.pack(fill="x", pady=(8, 0))
        self.sel_lbl = ttk.Label(row2, text=T("marked_none"))
        self.sel_lbl.pack(side="left")
        self.btn_preview_sel = ttk.Button(row2, text=T("watch_marked"), command=self.play_selection)
        self.btn_preview_sel.pack(side="right")

        # --- step 2: action
        f2 = ttk.LabelFrame(outer, text=T("step2"), padding=10)
        f2.pack(fill="x", pady=(8, 4))
        brow = ttk.Frame(f2)
        brow.pack(fill="x")
        self.btn_keep = ttk.Button(brow, text=T("keep_btn"), style="Big.TButton",
                                   command=lambda: self.export("keep"))
        self.btn_keep.pack(side="left", expand=True, fill="x", padx=(0, 6))
        self.btn_remove = ttk.Button(brow, text=T("remove_btn"), style="Big.TButton",
                                     command=lambda: self.export("remove"))
        self.btn_remove.pack(side="left", expand=True, fill="x", padx=(6, 0))

        mrow = ttk.Frame(f2)
        mrow.pack(fill="x", pady=(10, 0))
        ttk.Label(mrow, text=T("mode_label")).pack(side="left")
        ttk.Radiobutton(mrow, text=T("mode_precise"), variable=self.mode,
                        value="precise").pack(side="left", padx=(8, 0))
        ttk.Radiobutton(mrow, text=T("mode_fast"), variable=self.mode,
                        value="fast").pack(side="left", padx=(12, 0))
        ttk.Label(f2, text=T("original_safe"), style="Muted.TLabel").pack(anchor="w", pady=(6, 0))

        # --- status bar
        sb = ttk.Frame(outer)
        sb.pack(fill="x", pady=(8, 0))
        self.progress = ttk.Progressbar(sb, mode="determinate", maximum=100)
        self.progress.pack(side="left", fill="x", expand=True)
        self.cancel_btn = ttk.Button(sb, text=T("cancel"), command=self.cancel_job, state="disabled")
        self.cancel_btn.pack(side="left", padx=(8, 0))
        self.status = ttk.Label(outer, text=T("status_ready"), style="Muted.TLabel")
        self.status.pack(fill="x", pady=(4, 0))

    def _after_build(self):
        """Fill the freshly built widgets with the current state."""
        self._update_title()
        self._update_state()
        self._show_update_banner()
        if self.info:
            self.file_lbl.configure(text=self._file_label_text())
            if not self.info.has_video:
                self.preview.configure(text=T("audio_only"))
            self._refresh_labels()
            self._request_frame()

    def _on_lang_selected(self, e=None):
        name = self.lang_box.get()
        code = next((c for c, n in self._langs if n == name), None)
        if code and code != T.code:
            self.change_language(code)

    def change_language(self, code):
        if self._busy():
            return
        self.stop_play()
        T.set(code)
        self.settings["language"] = code
        save_settings(self.settings)
        self.root.focus_set()
        self.outer.destroy()
        self._build_ui()
        self._after_build()

    def _bind_keys(self):
        r = self.root

        def guard(fn):
            def h(e):
                if isinstance(e.widget, (tk.Entry, ttk.Entry, ttk.Combobox)):
                    return None
                fn(e)
                return "break"
            return h

        r.bind("<space>", guard(lambda e: self.toggle_play()))
        r.bind("<Left>", guard(lambda e: self.step(-1)))
        r.bind("<Right>", guard(lambda e: self.step(1)))
        r.bind("<Shift-Left>", guard(lambda e: self.step(-10)))
        r.bind("<Shift-Right>", guard(lambda e: self.step(10)))
        r.bind("<comma>", guard(lambda e: self.step_frame(-1)))
        r.bind("<period>", guard(lambda e: self.step_frame(1)))
        r.bind("<Home>", guard(lambda e: self.seek(0)))
        r.bind("<End>", guard(lambda e: self.seek(self.duration)))
        for k in ("i", "I"):
            r.bind(f"<KeyPress-{k}>", guard(lambda e: self.set_start(self.pos)))
        for k in ("o", "O"):
            r.bind(f"<KeyPress-{k}>", guard(lambda e: self.set_end(self.pos)))
        r.bind("<Control-o>", lambda e: self.open_dialog())

    def _enable_drag_drop(self):
        try:
            self.drop_target = FileDropTarget(self.root.winfo_id(), self.dropped_files)
        except Exception:
            self.drop_target = None  # drag & drop simply unavailable

    # ---------------- state ---------------- #
    def _busy(self):
        return self.job is not None

    def _update_state(self):
        loaded = self.info is not None
        busy = self._busy()
        st = "normal" if loaded and not busy else "disabled"
        for w in self.nav_buttons + [self.btn_set_start, self.btn_set_end, self.btn_go_start,
                                     self.btn_go_end, self.btn_preview_sel, self.btn_keep,
                                     self.btn_remove, self.start_entry, self.end_entry]:
            w.configure(state=st)
        self.cancel_btn.configure(state="normal" if busy else "disabled")
        self.lang_box.configure(state="disabled" if busy else "readonly")

    def _update_title(self):
        if self.info:
            self.root.title(f"{os.path.basename(self.info.path)} – {APP_NAME}")
        else:
            self.root.title(APP_NAME)

    def _file_label_text(self):
        info = self.info
        details = []
        if info.width:
            details.append(f"{info.width}×{info.height}")
        details.append(f"{info.fps:g} fps")
        details.append(T("info_sound") if info.has_audio else T("info_nosound"))
        return f"{os.path.basename(info.path)}    ({', '.join(details)})"

    def _refresh_labels(self):
        self.time_lbl.configure(text=f"{fmt_time(self.pos)} / {fmt_time(self.duration)}")
        focus = self.root.focus_get()
        if focus is not self.start_entry:
            self.start_var.set(fmt_time(self.sel_start))
        if focus is not self.end_entry:
            self.end_var.set(fmt_time(self.sel_end))
        if self.info:
            ln = self.sel_end - self.sel_start
            self.sel_lbl.configure(text=T("marked", start=fmt_time(self.sel_start),
                                          end=fmt_time(self.sel_end), length=fmt_time(ln),
                                          rest=fmt_time(self.duration - ln)))
        self.timeline.redraw()

    # ---------------- loading ---------------- #
    def open_dialog(self):
        if self._busy():
            return
        path = filedialog.askopenfilename(
            title=T("open_title"),
            filetypes=[(T("ft_video"), VIDEO_PATTERNS), (T("ft_all"), "*.*")])
        if path:
            self.load(path)

    def load(self, path):
        if self._busy():
            return
        path = os.path.normpath(path)
        if not os.path.isfile(path):
            messagebox.showerror(APP_NAME, T("err_file_not_found", path=path))
            return
        self.stop_play()
        self.set_status(T("status_opening"))
        self.root.config(cursor="watch")
        self.root.update_idletasks()
        try:
            info = probe(self.ffmpeg, path)
        except Exception as e:
            self.root.config(cursor="")
            self.set_status(T("status_open_failed"))
            messagebox.showerror(APP_NAME, T("err_open", error=e))
            return
        self.root.config(cursor="")
        self.info = info
        self.duration = info.duration
        self.pos = 0.0
        self.sel_start = 0.0
        self.sel_end = info.duration
        self.file_lbl.configure(text=self._file_label_text())
        self._update_title()
        if not info.has_video:
            self.preview.configure(image="", text=T("audio_only"))
        self._update_state()
        self._refresh_labels()
        self._request_frame()
        self.set_status(T("status_loaded"))

    # ---------------- navigation ---------------- #
    def seek(self, t, refresh_frame=True):
        if not self.info:
            return
        if self.playing:
            self.stop_play()
        self.pos = min(self.duration, max(0.0, t))
        self._refresh_labels()
        if refresh_frame:
            self._request_frame()

    def step(self, secs):
        self.seek(self.pos + secs)

    def step_frame(self, n):
        if self.info:
            self.seek(self.pos + n / self.info.fps)

    def set_start(self, t, seek=False):
        if not self.info:
            return
        t = min(self.duration, max(0.0, t))
        self.sel_start = t
        if self.sel_end < t:
            self.sel_end = t
        if seek:
            self.seek(t)
        else:
            self._refresh_labels()

    def set_end(self, t, seek=False):
        if not self.info:
            return
        t = min(self.duration, max(0.0, t))
        self.sel_end = t
        if self.sel_start > t:
            self.sel_start = t
        if seek:
            self.seek(t)
        else:
            self._refresh_labels()

    def _entry_commit(self, which):
        if not self.info:
            return
        var = self.start_var if which == "start" else self.end_var
        t = parse_time(var.get())
        if t is None:
            self.set_status(T("status_bad_time"))
            self._refresh_labels()
            return
        (self.set_start if which == "start" else self.set_end)(t)
        self.root.focus_set()

    # ---------------- preview ---------------- #
    def _preview_size(self):
        w = max(160, self.preview.winfo_width() - 4)
        h = max(90, self.preview.winfo_height() - 4)
        return w, h

    def _request_frame(self):
        if not self.info or not self.info.has_video:
            return
        self.frame_token += 1
        w, h = self._preview_size()
        self.grabber.request(self.info.path, self.pos, w, h, self.frame_token)

    def _on_preview_resize(self, e):
        if self._resize_after:
            self.root.after_cancel(self._resize_after)
        self._resize_after = self.root.after(250, lambda: (not self.playing) and self._request_frame())

    def _show_image(self, data):
        try:
            img = tk.PhotoImage(data=data, format="ppm")
        except tk.TclError:
            return
        self.photo = img
        self.preview.configure(image=img, text="")

    # ---------------- playback ---------------- #
    def toggle_play(self):
        if self.playing:
            self.stop_play()
            self._request_frame()
        else:
            self.start_play()

    def play_selection(self):
        if not self.info:
            return
        self.seek(self.sel_start, refresh_frame=False)
        self.start_play(until=self.sel_end)

    def start_play(self, until=None):
        if not self.info or self._busy():
            return
        if not self.info.has_video:
            self.set_status(T("status_no_picture"))
            return
        if until is None and self.pos >= self.duration - 0.05:
            self.pos = 0.0
        w, h = self._preview_size()
        self.play_fps = min(25, max(5, round(self.info.fps)))
        self.player.start(self.info.path, self.pos, self.play_fps, w, h)
        self.playing = True
        self.play_until = until
        self.play_pos0 = self.pos
        self.play_t0 = None  # set when first frame arrives
        self.play_shown = 0
        self.play_btn.configure(text=T("pause"))
        self.set_status(T("status_playing"))
        self.root.after(5, self._play_tick)

    def stop_play(self):
        if self.playing:
            self.playing = False
            self.player.stop()
            self.play_btn.configure(text=T("play"))
            self.set_status(T("status_paused"))

    def _play_tick(self):
        if not self.playing:
            return
        now = time.perf_counter()
        frames = self.player.frames
        if self.play_t0 is None:
            try:
                img = frames.get_nowait()
            except queue.Empty:
                self.root.after(10, self._play_tick)
                return
            if img is None:
                self._play_finished()
                return
            self.play_t0 = now
            self.play_shown = 1
            self._show_image(img)
        else:
            due = int((now - self.play_t0) * self.play_fps) + 1
            img = None
            while self.play_shown < due:
                try:
                    nxt = frames.get_nowait()
                except queue.Empty:
                    break
                if nxt is None:
                    self._play_finished()
                    return
                img = nxt
                self.play_shown += 1
            if img is not None:
                self._show_image(img)
        self.pos = min(self.duration, self.play_pos0 + (self.play_shown - 1) / self.play_fps)
        if self.play_until is not None and self.pos >= self.play_until:
            self.pos = self.play_until
            self._play_finished()
            return
        self.time_lbl.configure(text=f"{fmt_time(self.pos)} / {fmt_time(self.duration)}")
        self.timeline.redraw()
        self.root.after(max(5, int(1000 / self.play_fps / 2)), self._play_tick)

    def _play_finished(self):
        self.stop_play()
        self._refresh_labels()
        self.set_status(T("status_play_finished"))

    # ---------------- export ---------------- #
    def _codec_args(self, out_path):
        ext = os.path.splitext(out_path)[1].lower()
        v, a = [], []
        if self.info.has_video:
            if ext == ".webm":
                v = ["-c:v", "libvpx-vp9", "-crf", "32", "-b:v", "0", "-row-mt", "1",
                     "-deadline", "good", "-cpu-used", "4"]
            else:
                v = ["-c:v", "libx264", "-crf", "18", "-preset", "veryfast", "-pix_fmt", "yuv420p"]
        if self.info.has_audio:
            if ext == ".webm":
                a = ["-c:a", "libopus", "-b:a", "160k"]
            elif ext == ".avi":
                a = ["-c:a", "libmp3lame", "-b:a", "192k"]
            else:
                a = ["-c:a", "aac", "-b:a", "192k"]
        extra = ["-movflags", "+faststart"] if ext in (".mp4", ".m4v", ".mov") else []
        return v + a + extra

    def export(self, action):
        if not self.info or self._busy():
            return
        self.stop_play()
        a, b, d = self.sel_start, self.sel_end, self.duration
        eps = 0.05
        if b - a < eps:
            messagebox.showwarning(APP_NAME, T("warn_empty"))
            return
        if action == "remove":
            segments = []
            if a > eps:
                segments.append((0.0, a))
            if b < d - eps:
                segments.append((b, None))
            if not segments:
                messagebox.showwarning(APP_NAME, T("warn_whole"))
                return
        else:
            segments = [(a, b if b < d - eps else None)]

        src = self.info.path
        base, ext = os.path.splitext(src)
        fast = self.mode.get() == "fast"
        if not fast and ext.lower() not in (".mp4", ".mkv", ".mov", ".webm", ".m4v", ".avi"):
            ext = ".mp4"
        suffix = "_clip" if action == "keep" else "_cut"
        default = f"{os.path.basename(base)}{suffix}{ext}"
        out = filedialog.asksaveasfilename(
            title=T("save_title"), initialdir=os.path.dirname(src), initialfile=default,
            defaultextension=ext,
            filetypes=[(T("ft_same"), f"*{ext}"), (T("ft_mp4"), "*.mp4"),
                       (T("ft_mkv"), "*.mkv"), (T("ft_all"), "*.*")])
        if not out:
            return
        out = os.path.normpath(out)
        if os.path.normcase(os.path.abspath(out)) == os.path.normcase(os.path.abspath(src)):
            messagebox.showerror(APP_NAME, T("err_overwrite"))
            return

        steps, tmpdir = self.build_steps(segments, out, fast)
        self.job = ExportJob(steps, self.ui_queue, out, cleanup_dir=tmpdir)
        self.progress.configure(value=0, mode="determinate")
        self._update_state()
        self.set_status(T("status_working"))
        self.job.start()

    def build_steps(self, segments, out, fast):
        """Return (list of ffmpeg steps, temp dir or None) for the given kept segments."""
        src, d = self.info.path, self.duration
        ff = [self.ffmpeg, "-hide_banner", "-loglevel", "error", "-nostdin", "-y"]
        prog = ["-progress", "pipe:1", "-nostats"]
        steps = []
        tmpdir = None
        maps = []
        if self.info.has_video:
            maps += ["-map", "0:v:0"]
        if self.info.has_audio:
            maps += ["-map", "0:a:0"]

        def seg_args(s, e):
            r = ["-ss", f"{s:.3f}", "-i", src]
            if e is not None:
                r += ["-t", f"{e - s:.3f}"]
            return r

        def seg_len(s, e):
            return (e if e is not None else d) - s

        if fast:
            copy = ["-c", "copy", "-avoid_negative_ts", "make_zero", "-map_metadata", "0"]
            if len(segments) == 1:
                s, e = segments[0]
                steps.append((ff + seg_args(s, e) + maps + copy + prog + [out], None, T("step_saving")))
            else:
                tmpdir = tempfile.mkdtemp(prefix="videoclipper_")
                src_ext = os.path.splitext(src)[1] or ".mkv"
                parts = []
                for i, (s, e) in enumerate(segments):
                    p = os.path.join(tmpdir, f"part{i}{src_ext}")
                    parts.append(p)
                    steps.append((ff + seg_args(s, e) + maps + copy + prog + [p], None,
                                  T("step_copy_piece", i=i + 1, n=len(segments))))
                lst = os.path.join(tmpdir, "list.txt")
                with open(lst, "w", encoding="utf-8") as fh:
                    for p in parts:
                        fh.write("file '" + p.replace("\\", "/").replace("'", "'\\''") + "'\n")
                steps.append((ff + ["-f", "concat", "-safe", "0", "-i", lst, "-map", "0",
                                    "-c", "copy"] + prog + [out], None, T("step_joining")))
        else:
            codec = self._codec_args(out)
            if len(segments) == 1:
                s, e = segments[0]
                steps.append((ff + seg_args(s, e) + maps + codec + prog + [out],
                              seg_len(s, e), T("step_reencode")))
            else:
                fc, cat = [], ""
                for i, (s, e) in enumerate(segments):
                    rng = f"start={s:.3f}" + (f":end={e:.3f}" if e is not None else "")
                    if self.info.has_video:
                        fc.append(f"[0:v:0]trim={rng},setpts=PTS-STARTPTS[v{i}]")
                        cat += f"[v{i}]"
                    if self.info.has_audio:
                        fc.append(f"[0:a:0]atrim={rng},asetpts=PTS-STARTPTS[a{i}]")
                        cat += f"[a{i}]"
                nv = 1 if self.info.has_video else 0
                na = 1 if self.info.has_audio else 0
                outs = ("[v]" if nv else "") + ("[a]" if na else "")
                fc.append(f"{cat}concat=n={len(segments)}:v={nv}:a={na}{outs}")
                omaps = (["-map", "[v]"] if nv else []) + (["-map", "[a]"] if na else [])
                total = sum(seg_len(s, e) for s, e in segments)
                steps.append((ff + ["-i", src, "-filter_complex", ";".join(fc)] + omaps + codec
                              + prog + [out], total, T("step_reencode")))
        return steps, tmpdir

    def cancel_job(self):
        if self.job:
            self.job.cancel()
            self.set_status(T("status_cancelling"))

    def _job_done(self, result, payload):
        self.job = None
        self.progress.stop()
        self.progress.configure(mode="determinate", value=100 if result == "ok" else 0)
        self._update_state()
        if result == "ok":
            self.set_status(T("status_done", path=payload))
            self._done_dialog(payload)
        elif result == "cancelled":
            self.set_status(T("status_cancelled"))
        else:
            self.set_status(T("status_failed"))
            hint = "\n\n" + T("tip_fast") if self.mode.get() == "fast" else ""
            messagebox.showerror(APP_NAME, T("err_save_failed", error=payload) + hint)

    @staticmethod
    def open_file(path):
        """Open a file in its default application (e.g. the video player)."""
        if os.name == "nt":
            os.startfile(path)
        else:
            subprocess.Popen(["xdg-open", path])

    @staticmethod
    def show_in_folder(path):
        """Open the containing folder with the file selected."""
        if os.name == "nt":
            # explorer needs exactly /select,"path" — passing a list makes Python quote it wrongly
            subprocess.Popen(f'explorer /select,"{os.path.normpath(path)}"')
        else:
            subprocess.Popen(["xdg-open", os.path.dirname(path)])

    def _done_dialog(self, path):
        c = self.colors
        dlg = tk.Toplevel(self.root)
        dlg.title(APP_NAME)
        dlg.configure(bg=c["bg"])
        dlg.resizable(False, False)
        dlg.transient(self.root)
        body = ttk.Frame(dlg, padding=18)
        body.pack(fill="both", expand=True)
        ttk.Label(body, text="✅  " + T("done_saved"), font=("Segoe UI", 12, "bold")).pack(anchor="w")
        ttk.Label(body, text=path, wraplength=560, style="Muted.TLabel").pack(anchor="w", pady=(6, 14))
        row = ttk.Frame(body)
        row.pack(fill="x")

        def run(fn):
            try:
                fn(path)
            except Exception as e:
                messagebox.showerror(APP_NAME, T("err_open_output", error=e), parent=dlg)
                return
            dlg.destroy()

        play = ttk.Button(row, text=T("btn_play_output"), style="Big.TButton",
                          command=lambda: run(self.open_file))
        play.pack(side="left")
        ttk.Button(row, text=T("btn_show_folder"), style="Big.TButton",
                   command=lambda: run(self.show_in_folder)).pack(side="left", padx=8)
        ttk.Button(row, text=T("btn_close"), command=dlg.destroy).pack(side="right")
        dlg.bind("<Escape>", lambda e: dlg.destroy())
        dlg.update_idletasks()
        x = self.root.winfo_rootx() + (self.root.winfo_width() - dlg.winfo_width()) // 2
        y = self.root.winfo_rooty() + (self.root.winfo_height() - dlg.winfo_height()) // 3
        dlg.geometry(f"+{max(0, x)}+{max(0, y)}")
        play.focus_set()
        dlg.grab_set()

    # ---------------- update check ---------------- #
    def check_updates(self, manual):
        if manual:
            self.set_status(T("upd_checking"))

        def work():
            try:
                tag, url = latest_release()
                self.ui_queue.put(("update", manual, tag, url, None))
            except Exception as e:
                self.ui_queue.put(("update", manual, None, None, e))

        threading.Thread(target=work, daemon=True).start()

    def _update_result(self, manual, tag, url, error):
        if error is not None:
            if manual:
                self.set_status(T("status_ready"))
                messagebox.showwarning(APP_NAME, T("upd_failed", error=error))
            return
        if is_newer(tag):
            self.update_info = (tag, url)
            if manual:
                self.update_dismissed = False
            self._show_update_banner()
            if manual:
                self.set_status(T("upd_available", version=tag, current=APP_VERSION))
        elif manual:
            self.set_status(T("status_ready"))
            messagebox.showinfo(APP_NAME, T("upd_latest", current=APP_VERSION))

    def _show_update_banner(self):
        if self.update_info and not self.update_dismissed:
            tag, _ = self.update_info
            self.banner_lbl.configure(text="🎉  " + T("upd_available", version=tag, current=APP_VERSION))
            self.banner.pack(fill="x", pady=(8, 0), after=self.top_bar)
        else:
            self.banner.pack_forget()

    def _open_update(self):
        if self.update_info:
            import webbrowser
            webbrowser.open(self.update_info[1])

    def _dismiss_update(self):
        self.update_dismissed = True
        self._show_update_banner()

    # ---------------- misc ---------------- #
    def set_status(self, text):
        self.status.configure(text=text)

    def _poll(self):
        try:
            while True:
                msg = self.ui_queue.get_nowait()
                kind = msg[0]
                if kind == "frame":
                    _, token, data = msg
                    if token == self.frame_token and not self.playing:
                        self._show_image(data)
                elif kind == "progress":
                    _, pct, label, indeterminate = msg
                    if indeterminate:
                        if str(self.progress.cget("mode")) != "indeterminate":
                            self.progress.configure(mode="indeterminate")
                            self.progress.start(12)
                        self.set_status(label)
                    else:
                        if str(self.progress.cget("mode")) != "determinate":
                            self.progress.stop()
                            self.progress.configure(mode="determinate")
                        self.progress.configure(value=pct)
                        self.set_status(f"{label}  {pct:.0f} %")
                elif kind == "done":
                    self._job_done(msg[1], msg[2])
                elif kind == "update":
                    self._update_result(*msg[1:])
        except queue.Empty:
            pass
        latest = None
        while True:  # drag & drop: open the last file dropped
            try:
                latest = self.dropped_files.get_nowait()
            except queue.Empty:
                break
        self.root.after(30, self._poll)
        if latest:
            if self._busy():
                self.set_status(T("status_busy_drop"))
            else:
                self.load(latest)

    def show_help(self):
        messagebox.showinfo(T("help_title", app=APP_NAME),
                            T("help_text") + "\n\n" + T("help_footer", app=APP_NAME, version=APP_VERSION))

    def on_close(self):
        self.stop_play()
        if self.job:
            if not messagebox.askyesno(APP_NAME, T("ask_quit_busy")):
                return
            self.job.cancel()
        self.root.destroy()


def main():
    if os.name == "nt":
        try:
            import ctypes
            ctypes.windll.shcore.SetProcessDpiAwareness(1)
        except Exception:
            pass
    settings = load_settings()
    T.set(settings.get("language") or system_language())
    root = tk.Tk()
    ffmpeg = find_ffmpeg()
    if not ffmpeg:
        root.withdraw()
        messagebox.showerror(APP_NAME, T("err_no_ffmpeg"))
        return
    initial = sys.argv[1] if len(sys.argv) > 1 else None
    root.geometry("1040x780")
    app = App(root, ffmpeg, settings, initial)
    root.protocol("WM_DELETE_WINDOW", app.on_close)
    root.mainloop()


if __name__ == "__main__":
    main()
