# dropdl

Drop a link, get the file. A tiny music and video downloader for macOS, written in Rust.

Works with YouTube, SoundCloud, TikTok (no watermark) and [everything else yt-dlp supports](https://github.com/yt-dlp/yt-dlp/blob/master/supportedsites.md).

## Install

On an Apple Silicon Mac, paste this in Terminal:

```sh
d=$(mktemp -d) &&
curl -fL https://github.com/nsanchez9009/dropdl/releases/latest/download/dropdl-aarch64.zip -o "$d/dropdl.zip" &&
ditto -xk "$d/dropdl.zip" /Applications
```

Or build it yourself with [Rust](https://rustup.rs): clone the repo, run `packaging/bundle.sh`, and move `dist/dropdl.app` to Applications.

The first launch fetches yt-dlp, Deno and ffmpeg (about 350 MB on disk). After that the app checks daily and updates them and itself. **Check for Updates** does it right away.

## Use

- Drag a link onto **Audio** or **Video**.
- Or paste one with Cmd+V, then click Audio or Video (Cmd+1, Cmd+2).

Files land in Downloads at the best quality the site offers. They always open on a Mac:

- Video is MP4. It's only re-encoded (to H.265) if QuickTime couldn't play it.
- Audio is WAV if the site offers lossless, otherwise M4A or 320 kbps MP3.

If something fails, the row says why.

No window needed:

```sh
/Applications/dropdl.app/Contents/MacOS/dropdl audio "https://..." [folder]
```

Only download what you're allowed to.
