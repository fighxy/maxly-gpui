# FFmpeg in maxly-gpui

Windows and Linux release archives ship a separate, unmodified FFmpeg command-line executable
(`ffmpeg.exe` / `ffmpeg`) next to the client. maxly-gpui runs it as a child process to decode
video frames and sound. The client does not link against FFmpeg.

## License

These builds are the `lgpl` variants from FFmpeg-Builds. `ffmpeg -L` in them reports the GNU
Lesser General Public License, version 3 or later; `COPYING.LGPLv3.txt` and the GPLv3 text it
incorporates (`COPYING.GPLv3.txt`) are next to this notice. The builds are not `--enable-gpl`
builds.

The executable is a separate file: you may replace it with your own FFmpeg build, as long as it
supports the `pam` muxer, the `s16le` muxer, H.264/AAC decoding and the usual MP4 demuxer.

## Builds

Both builds come from the pinned FFmpeg-Builds autobuild
[`autobuild-2026-12-10-15-30`](https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/tag/autobuild-2026-12-10-15-30)
(FFmpeg `n9.1-34-g0cad0744d7`):

| Archive | SHA-256 |
|---|---|
| `ffmpeg-n9.1-34-g0cad0744d7-win64-lgpl-9.1.zip` | `aedf9ff363f2b12269b91a97e7c8efacda95504ab822f157ae9888ca27c74ef7` |
| `ffmpeg-n9.1-34-g0cad0744d7-linux64-lgpl-9.1.tar.xz` | `97b7c9a959ce10b41367a89b1d79e7d7941e2b6d924738ecfb13e74ce7643001` |

FFmpeg source: https://ffmpeg.org/download.html and https://git.ffmpeg.org/ffmpeg.git
(tag `n9.1`). Build scripts and the full configuration: the FFmpeg-Builds repository above.

On request the exact sources and build scripts used for any distributed binary are available.
