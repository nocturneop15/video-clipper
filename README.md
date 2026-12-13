# Video Clipper

A simple video cutting tool for beginners. It's **one file, `VideoClipper.exe`** (about 25 MB). Just run it; there's nothing to install.

The interface is in 🇬🇧 English and 🇨🇿 Czech. It starts in your Windows display language, and you can switch with the 🌐 box.

## How to use
1. Open a video. You can click **Open video…** (or press Ctrl+O), drag the file onto the window, or drop it onto the exe icon.
2. Find where your part begins and press **Set START here** (or the I key). Find where it ends and press **Set END here** (or the O key).
   You can also drag the green and orange markers on the timeline, or type times like `1:23` into the boxes.
3. Press **Watch marked part** to check it. The preview plays with sound.
4. Choose one of these:
   - **Save ONLY the marked part** (Ctrl+S): the part you marked becomes a new file.
   - **Cut OUT the marked part, save the rest**: the part you marked is removed, and the pieces before and after it are joined.

There are two cutting modes:
- **Precise** (default): cuts exactly at your marks. The video is re-encoded to H.264/AAC at high quality and saved as MP4 or MKV. Encoding uses the graphics card when available, in this order: Vulkan (NVIDIA, AMD, Intel), NVIDIA NVENC, AMD AMF, Media Foundation, and finally the CPU (x264). Large videos (from about 1080p) are also decoded on the graphics card. Decoding, colour conversion and encoding run in parallel.
- **Fast**: copies the video without re-encoding, so there's no quality loss and it takes seconds. The cut can only land on a keyframe, though, so it may move by a second or more.

**Sound** is kept together with the picture in both modes. If the file has more than one sound track (for example several languages or a director's commentary), pick one in the 🔊 box at the top. Each track is listed with its language, format and name. The track you choose is the one you hear in the preview and the one that is saved. Choose **No sound** to save the video silent. In Precise mode the sound is saved as stereo AAC; Fast mode copies the chosen track unchanged.

**HDR videos** (HDR10/PQ or HLG, such as 4K films) are tone-mapped for the preview. In Precise mode they're saved as standard (SDR) video so that they look right everywhere. Fast mode keeps the original HDR picture unchanged.

Your original file is never changed.

Keyboard: Space plays or pauses. ←/→ moves 1 s, and Shift+←/→ moves 10 s. `,` and `.` move one frame. Home and End jump to the start and end.

## What the program writes: only your saved video
Video Clipper is a single portable file. It **never** writes settings, logs, caches or temporary files, and it never unpacks anything at start-up.
- FFmpeg is compiled into the exe; there is no separate ffmpeg.exe or DLL.
- The window is drawn by the CPU, not through OpenGL or DirectX, so graphics drivers don't create shader caches.
- The Open and Save dialogs are told not to add files to Windows "Recent items".
- The update check only reads public release information from the GitHub API and stores nothing.

Outside the program's control:
- Windows remembers the window size of its standard Open/Save dialog for every program (registry `HKCU\…\ComDlg32\CIDSizeMRU`).
- When Precise mode uses the graphics card through Vulkan or Direct3D, the graphics **driver** stores a small shader/pipeline cache in its own folder (for example `%LOCALAPPDATA%\NVIDIA\GLCache`, a few bytes). NVIDIA NVENC and the CPU encoder don't cause this.

## Translations
English and Czech are built in. To add or fix a language, put a file named `VideoClipper.<code>.json` next to the exe, for example `VideoClipper.de.json`. Start from a copy of [`lang/en.json`](lang/en.json), translate the values (keep the keys and the `{placeholders}`), and set `_language_name`. The program only reads this file. Any text missing from a translation is shown in English.

## Building from source
You need:
- Rust (MSVC toolchain)
- Visual Studio 2022 Build Tools with C++, which include vcpkg
- LLVM, which provides libclang for the FFmpeg bindings

Build steps:
```powershell
# 1. static FFmpeg 9.1 + x264 (takes ~15 min the first time)
& "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\vcpkg\vcpkg.exe" install --triplet x64-windows-static
# 2. the exe
cargo build --release      # -> target\release\VideoClipper.exe
```

## License
GPL-3.0-or-later (see [LICENSE](LICENSE)), because the exe contains FFmpeg and x264, which are GPL.

Built with:
- [FFmpeg](https://ffmpeg.org) and [x264](https://www.videolan.org/developers/x264.html)
- [egui](https://github.com/emilk/egui) with [egui_software_backend](https://github.com/DGriffin91/egui_software_backend)
- [ffmpeg-next](https://github.com/zmwangx/rust-ffmpeg)
- [cpal](https://github.com/RustAudio/cpal) for sound output
