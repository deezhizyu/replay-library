# Plan

## Context
`C:\Users\admin\Desktop\dev\replay-library` is empty. The user wants a Windows replay-clip viewer in Rust that replaces the slow NVIDIA/AMD viewers: opens instantly, lists clips and thumbnails instantly, plays and scrubs instantly, compresses a clip to a maximum of 8 / 20 MB (or a custom size), and trims + exports a range with a chosen resolution, frame rate and video codec (HEVC, AV1, H.264) through a save-file picker. UI: gpui, following the design in `C:\Users\admin\Desktop\Rust Replay Viewer — UI Design-png` (Library, Player, Trim & export, Compress, Settings — video folders, Exporting, Exported). No proxies, no pre-indexing pass.

Answers from the user:
- **FFmpeg build:** LGPL shared build (GPU encoders AMF/NVENC/QSV, SVT-AV1 / openh264 software fallback). App license free to choose (MIT).
- **Toolchain:** agent installs LLVM (`winget install LLVM.LLVM`) and downloads a pinned, vetted BtbN FFmpeg LGPL shared build into gitignored `third_party/ffmpeg`.
- **Settings:** only the Folders page (+ indexing toggles, thumbnail cache rebuild/clear). Other nav items hidden.
- **Git:** local repo only, branch `main`. Workflows written but run once a remote exists.

Machine: Windows 11, AMD RX 7600 (AMF encoders, D3D11VA decode). Clips in `%USERPROFILE%\Videos\Radeon ReLive\<Game>\<Game>_replay_YYYY.MM.DD-HH.MM.mp4` and `Videos\Screen Recordings`.

## Order of work (from the user)
1. `git init -b main`.
2. Adapted copies from `blink-reminder`: `AGENTS.md` (same critical dependency-vetting rule, new project section, dependency table, FFmpeg binary vetting, commands), `CODE_STYLE.md` (verbatim — it is project-neutral), `CLAUDE.md` (`@AGENTS.md` / `@CODE_STYLE.md`), `PLAN.md` (this plan), `.gitignore` (`/target`, `/third_party`), `.github/workflows/ci.yml` + `release.yml` adapted (see CI below). First commit: `docs: add agent instructions, code style and plan`.
3. Toolchain: LLVM via winget, FFmpeg LGPL shared build (pinned tag + SHA256) into `third_party/ffmpeg`, `FFMPEG_DIR` set through `.cargo/config.toml` `[env]` (relative path).
4. Build the app, one Conventional Commit per logical step (scaffold, library scan, thumbnails, player, scrub, trim/export, compress, settings).

## Architecture (speed decisions)
- **Decode = FFmpeg libs in-process** via `ffmpeg-next` with frame-threaded software decode. Bypasses Windows' paid HEVC extension, handles H.264/HEVC/AV1 from ShadowPlay/ReLive/Game Bar. D3D11VA hardware decode is the planned upgrade if measurements need it.
- **Frame path:** software decode → `swscale` straight to **BGRA at the on-screen pixel size** (not source size) → `gpui::RenderImage` → `img()`. Every frame, filmstrip tile and hover tile is released with `drop_image` when it is replaced or its view closes, so graphics memory does not grow. Library thumbnails go through `ThumbnailCache`, which keeps the 400 most recently used.
- **Player threads:** demux+decode thread → bounded frame queue (8 frames) → UI pulls the frame matching the clock on `request_animation_frame`. Audio is decoded, resampled (`swresample` → f32 at device rate) and played through `cpal`. **The audio clock is master**, minus the output latency that `cpal` reports. Drift up to 0.5 s is smoothed, larger drift is corrected at once. The output is reopened when Windows invalidates it (default device changed or lost). Audio is silent at speeds other than 1×. Closing a player never waits for its threads.
- **Seeking:** during a drag, seek to the previous keyframe and show that frame at once; on release decode forward to the exact frame. The clock and the sound wait until the exact frame is on screen. The filmstrip (28 tiles) and hover previews come from a second decoder, filled left to right in the background.
- **Damaged clips:** a packet that does not decode is skipped. A clip without a stored length is measured by reading its packets. A clip that cannot be opened returns to the library with a notice.
- **Instant library:** `read_dir` (recursive) on a background thread; `DirEntry` metadata gives size and time without opening files. Title + date parsed from the filename (ReLive, ShadowPlay, Game Bar / Screen Recording patterns), falling back to modified time. Grid renders immediately. Duration/resolution/fps/codec and thumbnails are filled **lazily, visible rows first**, by a worker pool (N = cores/4, at least 2, at background priority) — no pre-index pass.
- **Persistent cache** (so the second launch is instant): `%LOCALAPPDATA%\replay-library\`: `probes.toml` with probe results and `thumbnails\<id>.jpg` (320 px wide), both keyed by a hash of path, size and modified time.
- **Export / compress = bundled `ffmpeg.exe` subprocess** (same LGPL build), `-progress pipe:1` parsed for % / speed / remaining, cancel = kill. `-ss` before `-i` for fast accurate seek, encoder picked by availability: `{hevc,av1,h264}_{amf,nvenc,qsv}` → software `libsvtav1` / `libopenh264` / `libkvazaar` (this LGPL build has all three, so every codec has a software fallback). Encoder availability probed once at startup in background (1-frame null encode per candidate), cached.
- **Compress to size:** pure planner fn: `target_bytes, duration, source (w,h,fps)` → `(resolution, fps, video_kbps, audio_kbps)`; ladder per design (8 MB → 720p30 H.264 @ 64 kbps audio, 20 MB → 1080p30, custom scales). Budget 95% of target to absorb overshoot; after encode, if file > target, re-run (3 passes at most) at `video bitrate × target/actual × 0.96`, with the audio bytes taken out of both sizes. Unit tested.
- **Startup:** window opens with last library list from cache before any scan; FFmpeg DLLs are loaded at startup (dynamic link, ~tens of ms) — measure, and switch to delay-load only if measured slow.

## Dependencies (each vetted per AGENTS.md before it enters `Cargo.toml`; versions confirmed at add time)
| Crate | Why |
|---|---|
| `gpui` 0.2.x | UI, windows, rendering, images, timers |
| `ffmpeg-next` =9.0.0 (+ `ffmpeg-sys-next`) | Demux, decode (D3D11VA), swscale, swresample, avfilter, mjpeg thumbnails |
| `cpal` | Audio output (WASAPI) |
| `notify` | Watch folders for new clips (setting "Watch for new clips") |
| `serde` + `toml` | Settings and probe cache |
| `anyhow` | Errors |
| `windows` (same version as gpui's, already in tree) | Registry reads for capture-folder detection, `SHGetKnownFolderPath`, "Show in folder" (`SHOpenFolderAndSelectItems`) |
| `winresource` (build) | Exe icon |
External binary: BtbN FFmpeg LGPL shared win64 build, pinned release + SHA256, recorded in AGENTS.md with vetting notes (official BtbN/FFmpeg-Builds GitHub releases built by github-actions).

## Layout
Cargo binary crate, edition 2024, file-per-module (no `mod.rs`), inline tests, `assets/` (Inter + JetBrains Mono TTF, icons as SVG, `icon.ico`).
```
src/main.rs              App::run, fonts, settings, window
src/theme.rs             Design tokens
src/assets.rs            Embedded icons and fonts
src/app_paths.rs         Settings and cache locations
src/settings.rs          Folders, watch, hover previews, thumbnail size; TOML in %APPDATA%\replay-library
src/capture_folders.rs   First-start detection of recorder save folders
src/library.rs           Clip scan, grouping, sort, search
src/library_model.rs     Library state: scan, folder watcher, probe cache, hover strips
src/indexer.rs           Worker pool for probes and thumbnails, visible clips first
src/clip_name.rs         Filename → title + timestamp
src/local_time.rs        Dates and local time
src/probe_cache.rs       Probe results on disk
src/recycle_bin.rs       Delete to the Recycle Bin
src/format.rs            Durations, timecodes, sizes
src/mutex_ext.rs         Lock without repeating poison handling
src/media/source.rs      Open a clip, probe, seek, decode loop shared by video and audio
src/media/playback.rs    Video decode thread, seek, frame queue
src/media/audio.rs       Audio decode, resample, cpal output, audio clock
src/media/convert.rs     swscale to BGRA or RGB
src/media/filmstrip.rs   Timeline and hover tiles
src/media/thumbnail.rs   Poster frame and JPEG
src/media/render_image.rs  BGRA bytes → gpui image
src/export_options.rs    Codecs, ladders, bitrates
src/compress_plan.rs     Size-target planner
src/trim_selection.rs    In/Out selection and ruler marks
src/transcode.rs         Encoder detection, ffmpeg.exe arguments, run with progress, passes, cancel
src/views/               app_view, library_view, settings_view, player_view + player_view/{workspace,export_panel,file_size_tab,export_dialog}
src/components/          button, icon, panel, pointer_surface, slider, text_field, thumbnail_cache, timeline, titlebar, toggle
```

## Key behavior (per design)
- **Library:** search (Ctrl+K), thumbnail size slider (grid columns), sort menu (Newest / Oldest / Largest / Longest / Name), date groups, cards with res badge (`1440p60`), duration, title, `time · size`. Hover: orange ring, hover-scrub across the strip. The last opened clip keeps a gray ring and a "Last viewed" badge until another is opened. Footer: count · total size, index status. Click → Player. Virtualized list (`uniform_list` over rows) so thousands of clips cost nothing.
- **Player:** back to Library, title + date, info chip (`2560×1440 · 60 fps · HEVC · 48 Mbps`), video letterboxed, filmstrip timeline with playhead and hover preview + timestamp, prev/play/next clip, volume, time `00:18.42 / 00:42.00`, speed (0.25–2×), fullscreen, Export. Keys: Space, ←/→ (5 s), ,/. (frame step), I/O (In/Out in Export), F, M, D (statistics), Esc.
- **Export:** one panel, one **Export** button in the Player. In/Out handles on the filmstrip, In/Out/Length fields, Reset, Loop clip. Entering Export, releasing a handle and Reset move the playhead to In; after a pause or a click inside the selection Play continues from there. Right panel has two tabs. **File size** (default): 8 MB / 20 MB / Custom MB are a maximum, H.264, resolution, frame rate and bitrate chosen by the planner over the selection; a clip that already fits in H.264 at its original parameters keeps them and is not inflated. **Custom**: resolution and frame rate (source, standard ladder ≤ source, or a typed value), codec cards (AV1 disabled with reason when no encoder), audio AAC / Opus, video/audio bitrate, estimated size. All values start from the original clip; changing the codec converts the bitrate (audio: Opus = 0.75 × AAC, rounded up to 32/48/64/96/128/160/192/256/320 kbps). **Export…** (full width) → native save dialog (default `<title>-clip.mp4` or `<title>-<n>mb.mp4`) → Exporting dialog (%, speed, elapsed, remaining, encoder, Cancel) → Saved dialog (size, length, took, format, Show in folder).
- **Settings — Folders:** list with path, count · size, kind badge, enable toggle, delete; Add folder (folder picker + drop). Indexing: Watch for new clips, Hover-scrub previews, Thumbnail cache size + Rebuild / Clear.
- **First start (no settings file):** detect each recorder's save folder and add the ones that exist on disk, with the matching kind badge:
  - AMD Adrenalin / ReLive: `HKCU\Software\AMD\DVR\CaptureFileOutput` (REG_SZ; on this machine `C:\Users\admin\Videos\Radeon ReLive`), fallback `%USERPROFILE%\Videos\Radeon ReLive`.
  - NVIDIA ShadowPlay / NVIDIA App: `HKCU\Software\NVIDIA Corporation\Global\ShadowPlay\NVSPCAPS\DefaultPathW` (REG_BINARY, UTF-16), fallback `%USERPROFILE%\Videos` scanned for `*.DVR.mp4` game subfolders; verify the NVIDIA App key on a machine with it if available.
  - Xbox Game Bar: Captures known folder (`SHGetKnownFolderPath(FOLDERID_Captures)` / User Shell Folders `{EDC0FE71-98D8-4F4A-B920-C8DC133CB165}`), fallback `%USERPROFILE%\Videos\Captures`.
  - Windows Snipping Tool: `%USERPROFILE%\Videos\Screen Recordings` (exists here, 8 clips).
  - Nested duplicates removed (a folder inside another added folder is not added twice). Detection runs only when no settings file exists; result saved immediately. Path-parsing logic (UTF-16 binary, env expansion, dedupe) is pure and tested.
- Custom titlebar with minimize / maximize / close (gpui window control areas).

## CI (adapted from blink-reminder)
- `ci.yml`: `windows-latest`, download the pinned FFmpeg LGPL build (checksum-verified) to `third_party/ffmpeg`, LLVM is preinstalled on the runner, then `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`. Same `Swatinem/rust-cache` pin and cache rules.
- `release` job in `ci.yml` (tags only, after `check` and `audit`): tag `vX.Y.Z` = `Cargo.toml` version → build release → zip `replay-library.exe` + FFmpeg DLLs + `ffmpeg.exe` + FFmpeg LICENSE → SHA256 → GitHub release.
- FFmpeg download step in one shared script (`scripts/fetch-ffmpeg.ps1`) used locally and in both workflows.

## Skipped (not asked)
Settings pages other than Folders, macOS/Linux, stream-copy (lossless, keyframe-snapped) export, multi-clip merge, tagging/favorites, single-instance guard.

## Risks to check first
- gpui 0.2 per-frame `RenderImage` at 60 fps: measure upload cost and confirm `drop_image` frees atlas space. Fallback: reuse a fixed-size frame and keep the scaled size ≤ view size.
- `ffmpeg-next` 9.0.0 with `ffmpeg-sys-next` 9.1.1 against the FFmpeg 9.0.2 build: compiles and initializes (verified); watch for API gaps.
- D3D11VA device creation when gpui already owns a D3D11 device — use a separate device (no sharing needed on the CPU-copy path).
- AMF HEVC/AV1 1-pass rate control overshoot for compress-to-size (mitigated by the re-run rule).
- Software HEVC (`libkvazaar`) and H.264 (`libopenh264`) are slow and weak at rate control: prefer GPU encoders, show "Software" in the encoder row.

## Verification
- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test` locally (Windows) — tests cover clip-name parsing, grouping/sort/search, compress planner, ffmpeg argument building, progress parsing, settings round-trip.
- Run the app (`cargo run --release`) against `%USERPROFILE%\Videos`: measure cold start to first painted grid, thumbnail fill time for the 66 local clips, seek latency (log timings), 1440p/4K playback with dropped-frame counter in debug builds.
- Export a 20 s trim in each codec via AMF, verify output with bundled `ffprobe` (codec, res, fps, duration ±1 frame). Compress to 8 MB and 20 MB, assert size ≤ target.
- Screenshot each screen and compare against the design PNGs.

## Implementation status
Built and verified on Windows 11 (AMD RX 7600):
- Library: recursive scan on a background task (56 clips in ~9 ms), filename parsing for Radeon ReLive, ShadowPlay, Game Bar and Snipping Tool names, date groups, sort, search (Ctrl K), thumbnail size slider, lazy probe + JPEG thumbnails (visible clips first, then the rest), probe cache in `%LOCALAPPDATA%`, hover-scrub previews (12 keyframes per hovered clip, kept in memory), folder watcher with a 1 s quiet period.
- Player: software decode with frame threads (4K60 HEVC averages 3.7 ms per frame in a release build), BGRA conversion at the on-screen size, audio through `cpal` with the audio clock correcting the video clock, 28-tile keyframe filmstrip, hover preview, two-stage seek (keyframe at once while paused, exact frame after; during playback only the exact frame), clock and sound held until the exact frame is on screen, audio output reopened when the Windows default device changes, speed 0.25 to 2x (audio muted off 1x), frame step, loop clip.
- Export: `ffmpeg.exe` subprocess with GPU encoder auto-detection, progress dialog with the pass number, up to three passes when a size target is overshot, native save dialog. H.264 output is always 8-bit, because hardware encoders reject 10-bit HDR input.
- Settings: Folders page with first-start detection, indexing toggles, cache rebuild and clear.

Not done: D3D11VA hardware decode (software decode was fast enough in measurements; add it only when a measured clip drops frames), a separate audio path for speeds other than 1x, hover previews cached on disk, NVIDIA folder detection verified on a machine that has NVIDIA software.

## Known gaps
- Some AMD ReLive recordings have a sound track that is seconds shorter than the picture. The sound lags or ends early in other players too; the app does not repair it.
- HDR clips export without tone mapping, so colours can look flat.
- Only the first audio track is played and exported.
- No hardware decode (D3D11VA). Software decode kept 4K60 HEVC at 60 fps, so it is deferred until a measured clip drops frames.
- Audio is muted at playback speeds other than 1x.
- Audio was never listened to by the agent; only the clock and the decoded samples were checked.
- NVIDIA ShadowPlay folder detection is untested; the development machine has no NVIDIA software.
- Commits are large, not one logical change each.
