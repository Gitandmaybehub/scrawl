---
name: scrawl
description: Read and dig into Scrawl screen captures, where someone recorded their screen while talking, clicking and drawing red marks on it. Use whenever a message contains a Scrawl capture (a line like `Scrawl 0:12 · App “Window”` followed by `Files: /path/to/….scrawl`, an older `[scrawl 0:12 · …]` line, a `.scrawl` bundle path, or a contact-sheet.png from one), when the user says "look at my scrawl" or refers to something they just recorded or drew, or when you need the `scrawl` CLI to zoom into a moment, pull frames, send a capture to a session, or export one as video.
---

# Scrawl captures

Scrawl records someone's screen, voice, clicks and red ink, then packs the result into a `.scrawl` folder (a bundle). They send it to show you a problem instead of describing it, so the capture is the bug report. Read it closely before you answer, and don't ask them to explain again what the capture already shows. If something is unclear, look closer with `scrawl zoom` first.

## What a paste looks like

```text
Scrawl 0:33 · Google Chrome “Book a Detail” · https://example.com/book
Files: /Users/me/Library/Application Support/scrawl/captures/scrawl-1792432139176.scrawl
Use contact-sheet.png first (already attached if pasted); only open a specific frames/frame-NN.png (uncropped in frames-full/) or run scrawl zoom when a detail is unreadable or moving.
#1 0:04 (clicked “New tab”) “Command T should make a tab here.”
#2 0:14 ⚑ “Okay,”
✎① 0:11 “make this bigger”
✎② 0:12 “and use the Yelp logo here.”
```

Or, in native video mode (for models that read `.mp4` with audio directly, such as Gemini in Antigravity):

```text
Scrawl 0:21 · Google Chrome “Book a Detail” · https://example.com/book
Video (screen, red drawings, and voice audio): /Users/me/Library/Application Support/scrawl/captures/scrawl-1792432139176.scrawl/agent.mp4
Watch and listen to agent.mp4 directly before acting; only inspect frames/ if a tiny detail needs zooming. Files: /Users/me/Library/Application Support/scrawl/captures/scrawl-1792432139176.scrawl
```

- Line 1 is the length, the app and window, and the page address for a browser. `Files:` is the bundle folder.
- Do look at the pictures first. A problem can show in a frame without being marked or mentioned.
- `#N M:SS` is keyframe N (the number in its white chip on the contact sheet) and what was said while it was on screen. An action in parentheses comes first when the frame was cut on it.
- `✎` is a drawing: its shape, what it was drawn on, then the words said from then on. `text “…”` is text read off the screen under it. `near text “…”` means it sat beside that text, so check the picture. `✎①` `✎②` number several drawings on one picture.
- `·` is another action (click, scroll, drag, shortcut, window) or an app value. `⚑` is a flagged moment and `⟨Name⟩` a new screen the app reported.
- Other lines that can appear near the top are `For session:`, `Screen:`, `Note:` and `No transcript:`. Coordinates are fractions of the captured area from the top left.
- Older pastes start with `[scrawl …]` and use `- #N (M:SS)`. Their scroll directions are reversed.

The paste already holds all of `summary.md`, so don't read that file again. Open `scrawl.json` only for what the text leaves out (word times, mark boxes). If you already read this guide in this chat, don't read it again.

Refer to moments as "#2 0:14" so the person can find them on the contact sheet.

## Reading a bundle

1. If the paste points at `agent.mp4` (`Video (screen, red drawings, and voice audio): ...`), open that single video file directly with your file/media reader (when your model supports video + audio) instead of opening `frames/` or `summary.md`.
2. Otherwise, look at `contact-sheet.png` first (it is already attached when pasted with the shortcut, so do not open it a second time). Keyframes run left to right, top to bottom, each numbered in a white chip in a top corner.
3. Stay token-efficient: do **not** open every PNG in `frames/` or `frames-full/` by default. Only open the one or two specific `frames/frame-NN.png` images (or run `scrawl zoom`) where small text, a tiny detail, or motion is actually unclear on the contact sheet.
4. Speech recognition mishears names and code terms, so trust the screen when it and the words disagree.

What the drawings mean:

- Match each numbered picture to the words on its line. Quick connected strokes can be one drawing. Older captures and sheets with more than 12 drawings can put several marks in one picture. `scrawl inspect --marks` or `scrawl zoom --mark` picks out one mark.
- A ripple around the cursor is a click or tap, and a finger trail is a swipe.
- A glowing red trail that tapers off is the laser pointer, used to point without leaving a mark.

Other files: `scrawl.json` is the full manifest (keyframes, `marks` with shape and box, `events`, `transcript.words` with times, app `context`, `pageUrl`, `autocrop`). `recording.mp4` or `.mov` and `audio.wav` are the source media. A `.media-pending` file means the video is still being copied from another Mac.

## The scrawl CLI

`scrawl` is the Scrawl app's own binary. If `command -v scrawl` finds nothing, use `/Applications/Touch Up.app/Contents/MacOS/scrawl` on this fork, or `/Applications/Scrawl.app/Contents/MacOS/scrawl` for the original app (or the same path under `~/Applications`), and tell the person they can put it on PATH with Install in Scrawl's Settings › Agents. It runs only on the Mac with Scrawl installed. Anywhere else, read `contact-sheet.png`, `frames/` and `scrawl.json` directly. Every command takes a bundle path, and most default to `latest`, the newest capture. Quote the path, because it usually contains `Application Support`.

### Look closer at a moment

Use `zoom` when the problem is motion (an animation, a jump, a flicker) or happens between keyframes, or when you can't tell what a mark points at:

```sh
scrawl zoom <bundle> --at 0:21                 # a time, M:SS or seconds
scrawl zoom <bundle> --at "the width changes"  # or a phrase they said
scrawl zoom <bundle> --at 0:21 --span 1 --frames 16 --full
scrawl zoom <bundle> --mark 2                  # the mark shown as ✎② in the text
scrawl zoom <bundle> --mark 1 --frame 4        # ✎① of keyframe #4, when several have a ✎①
```

It prints the path of a PNG sheet of frames around that moment, the time of each cell, and what was said. Open the PNG and look at it before you act on the feedback. `--span` is the seconds covered (default 2, a quarter of it before the moment), `--frames` the number of cells (default 12), and `--full` shows the whole screen instead of the crop. The cells are numbered from #1 within the sheet, so those numbers aren't keyframe numbers.

`--mark` takes a mark's number from the text or its id (`m2`) and centres the sheet on the time it was drawn, with only that mark's ink, drawn whole from the moment it starts. `scrawl inspect <bundle> --marks` lists every mark (`#2 ✎② 0:09 marked (2 strokes) · m2`: keyframe, number, time, shape, what it was drawn on, id), and `--marks --json` gives the same as JSON.

### Other commands

```sh
scrawl inspect <bundle>               # summary.md, the text above
scrawl inspect <bundle> --mode compact|detailed|video
scrawl inspect <bundle> --json        # scrawl.json
scrawl inspect <bundle> --marks       # the marks, numbered as in the text [--json]
scrawl video <bundle> [--fps 2] [--size 1280] [--clipboard]  # compact burned-in agent.mp4 + 3-line prompt
scrawl frames <bundle> --from 0:04 --to 0:06 [--fps 4]   # plain PNGs of a range; prints their paths
scrawl send <bundle> --session ses_…  # queue the capture into an OpenCode session
scrawl send <bundle> --clipboard      # copy the summary text to the clipboard
scrawl export <bundle> [--out demo.mp4] [--zoom] [--crop auto|full|x,y,w,h] [--size 1920]
```

- `zoom` and `frames` write into `<bundle>/zoom/`. Leave the rest of the bundle as it is, because Scrawl manages those files and cleans them up.
- `send` without `--session` goes to the session the capture was addressed to (the `For session:` line), and otherwise to the most recently active session. With a recorded destination it refuses a different `--session` unless you pass `--reroute`, so check with the person before rerouting.
- `export` writes one `.mp4` with the ink and clicks burned in and the audio in sync (default `~/Movies/Scrawl/<bundle>.mp4`). `--zoom` eases in toward the activity. `--no-ink`, `--no-clicks`, `--hevc` and `--fps` are also available.
- Video and audio go to the Trash 7 days after a capture unless the person changed that in Settings. After that `zoom`, `frames` and `export` can't read the video, but `frames/`, the contact sheet and `scrawl.json` remain.
- `scrawl <command> --help` lists every flag, and `scrawl skill` prints this guide as the installed version knows it.
