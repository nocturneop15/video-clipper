# Video Clipper

A simple video cutting tool for beginners. It is one file, **`VideoClipper.exe`**, so there's nothing to install. Download it from the [Releases](../../releases) page.

The app comes in 🇬🇧 English and 🇨🇿 Czech, and you can add other languages with a text file (see [Translations](#translations)).

## How to use
1. Open a video. You can click **Open video…**, drag the file onto the window, or drop it onto the exe icon.
2. Find where your part begins and press **Set START here** (or the I key). Find where it ends and press **Set END here** (or the O key).
   You can also drag the green and orange markers on the timeline, or type times like `1:23` into the boxes.
3. Press **Watch marked part** to check it. The preview plays without sound.
4. Choose one of these:
   - **Save ONLY the marked part**: the part you marked becomes a new file.
   - **Cut OUT the marked part, save the rest**: the part you marked is removed, and the pieces before and after it are joined.

There are two cutting modes:
- **Precise** (default): cuts exactly at your marks. The video is re-encoded with H.264/AAC at high quality (CRF 18).
- **Fast**: copies the video without re-encoding, so there's no quality loss and it takes seconds. The cut can only land on a keyframe, though, so it may move by a second or two.

Your original file is never changed.

Keyboard: Space plays or pauses. ←/→ moves 1 s, and Shift+←/→ moves 10 s. `,` and `.` move one frame. I sets START, O sets END.

## Updates
When the app starts, it checks this repository's [latest release](../../releases/latest) in the background. If a newer version exists, a banner appears with a **Download** button. You can also check at any time with the **🔄 Updates** button.
The check only reads public release information from the GitHub API and sends nothing about you or your videos.
To turn off the automatic check, add `"check_updates": false` to `%APPDATA%\VideoClipper\settings.json`.

## Translations
All texts are stored in `lang/<language-code>.json`. English (`en.json`) is the base: any text missing from another language falls back to English.

- When the app starts for the first time, it uses the Windows display language if a translation for it exists. After that, you can switch languages at any time with the 🌐 box at the top right. Your choice is saved in `%APPDATA%\VideoClipper\settings.json`.
- **To add or fix a translation without rebuilding:** create a `lang` folder next to `VideoClipper.exe` and copy [`lang/en.json`](lang/en.json) into it under a new name, for example `de.json`. Translate the values (keep the keys and the `{placeholders}`), set `_language_name` (for example `Deutsch`), and restart the app. Files in that folder override the built-in ones.
- Pull requests with new languages are welcome.

## Česky
Jednoduchý nástroj na stříhání videa pro začátečníky. Stačí jeden soubor `VideoClipper.exe` ze stránky [Releases](../../releases), nic se neinstaluje. Otevřete video, označte ZAČÁTEK a KONEC a zvolte, jestli chcete označenou část uložit samostatně, nebo ji z videa vystřihnout. Jazyk přepnete v poli 🌐 vpravo nahoře.

## Technologies (all open source)
- Python 3 + Tkinter (PSF license)
- [FFmpeg](https://ffmpeg.org), GPL build from [BtbN/FFmpeg-Builds](https://github.com/BtbN/FFmpeg-Builds), bundled inside the exe
- [PyInstaller](https://pyinstaller.org), for packaging

## Building
```powershell
.\build.ps1
```
The script installs PyInstaller, downloads FFmpeg, and creates `dist\VideoClipper.exe`.

You can also run it from source with `python video_clipper.py`, as long as `ffmpeg.exe` is next to the script or on your PATH.

## License
The Video Clipper source code is licensed under the MIT License (see [LICENSE](LICENSE)).
The released exe bundles FFmpeg, which is licensed under the GPL. The FFmpeg source code is available at https://ffmpeg.org and https://github.com/BtbN/FFmpeg-Builds.
