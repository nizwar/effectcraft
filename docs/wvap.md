# `.wvap` export

File ▸ Export ▸ WVAP… (`file.exportWvap`) writes the active comp as a `.wvap` video animation:
HEVC pictures that carry the colour and, beside or below it, the alpha, so that phones decode
them in hardware; Opus audio; several animations played by key; events; and slots where the app
draws its own picture or text (an avatar, a user name). The file is encrypted with AES-256-GCM,
like a `.wanim`, so that only players holding the key can read it. The crate is `crates/wvap`
(`effectcraft-wvap`); the format is the WVap repository's `SPEC.md`, version 1.

Use `.wvap` for full-screen effects (entrances, gifts): footage-like pictures where most pixels
change every frame. Sprite animations that are not full screen stay [`.wanim`](wanim.md).

The menu entry opens a dialog with the file, the quality, where the animations come from, the
encoder, the video size and the alpha size. The other parameters are for scripts and agents.

## What the exporter does

1. Every frame is rendered on the CPU renderer at comp size, without the slot layers.
2. The pixels that are ever visible, over all exported frames, make the **content rectangle**:
   everything outside it is transparent in every frame and is not stored. The canvas stays the
   comp's size.
3. The video picture holds the content rectangle × `scale` (colour, premultiplied: transparent
   pixels are black) and, unless every frame is opaque over it, the alpha at half that size
   (`alphaScale`), plus one grey region per masked slot. Regions start on multiples of 16 pixels
   and are 16 pixels apart, the gaps filled by repeating each region's edge, so that chroma
   subsampling and the encoder's filters never mix them. They go beside or below the colour,
   whichever needs fewer pixels; the picture is padded to a multiple of 16 (no cropping).
4. The picture must fit HEVC level 4.1 (at most 4096 pixels per side and 2 228 224 pixels), so
   that every phone with an HEVC decoder plays it. A comp that doesn't fit at the asked scale is
   an error that names the largest `scale` that fits.
5. Colour is converted to BT.709 limited-range 4:2:0 and encoded: by **x265** when it is
   installed (`encoder: "auto"`, the default), else by the built-in encoder. An IDR picture
   starts every chunk (about two seconds, `chunkSeconds`, and at every animation start), and no
   picture refers to another chunk, so players can seek, loop and stream by chunk.
6. The comp's audio is mixed and encoded as Opus at 48 kHz (`audioKbps`, mono when both
   channels are the same). A silent comp has no audio.

The result says which encoder was used and what the file holds: bytes, video and audio bytes,
the coded picture size, the HEVC level, the average and peak video bit rate, and per animation
its frame count.

## Encoders and quality

| Encoder | | |
|---|---|---|
| `x265` | The x265 command-line encoder, run as a separate program (found on `PATH`, in `/opt/homebrew/bin` or `/usr/local/bin`, or at `x265`). Never linked or shipped with EffectCraft | `--preset slower`, CRF, up to 4 B-pictures with closed groups of pictures, auto-variance AQ (`--aq-mode 3`), psycho-visual RD (`--psy-rd 2`, `--psy-rdoq 1`). The smallest files |
| `builtin` | `effectcraft-hevcenc`, pure Rust: I and P pictures, constant QP | Works everywhere; files are larger at the same quality |

`quality` picks the x265 CRF or the built-in QP; `crf` sets either directly (0 to 51, lower is
better and larger).

| `quality` | x265 CRF | built-in QP |
|---|---|---|
| `small` | 34 | 32 |
| `balanced` (default) | 30 | 28 |
| `high` | 26 | 24 |

Measured on a 750 × 1624, 3-second full-screen entrance (a feathered light burst, a sweeping
ribbon, a landing card, sparkles and a drop-shadowed title, over transparency; PSNR and SSIM of
what a player draws against the rendered comp, premultiplied RGBA):

| Encoder | Setting | File | Video kbit/s (avg / peak) | PSNR | SSIM colour / alpha |
|---|---|---|---|---|---|
| x265 | CRF 38 | 102 KB | 267 / 397 | 39.17 dB | 0.9955 / 0.9884 |
| x265 | CRF 34 (`small`) | 133 KB | 351 / 525 | 40.15 dB | 0.9970 / 0.9910 |
| x265 | CRF 30 (`balanced`) | 180 KB | 477 / 715 | 40.86 dB | 0.9978 / 0.9926 |
| x265 | CRF 26 (`high`) | 249 KB | 659 / 997 | 41.31 dB | 0.9983 / 0.9935 |
| x265 | CRF 22 | 347 KB | 921 / 1377 | 41.60 dB | 0.9986 / 0.9940 |
| built-in | QP 32 (`small`) | 133 KB | 351 / 513 | 39.49 dB | 0.9953 / 0.9877 |
| built-in | QP 28 (`balanced`) | 200 KB | 529 / 755 | 40.41 dB | 0.9967 / 0.9904 |
| built-in | QP 24 (`high`) | 305 KB | 809 / 1140 | 41.10 dB | 0.9976 / 0.9922 |

The coded picture is 752 × 2320: the colour region with the half-size alpha below it. At the same
size x265 is about 0.7 dB better than the built-in encoder (133 KB: 40.15 against 39.49 dB).
Quality stops improving much near 41 dB, where the half-size alpha and 4:2:0 chroma at sharp
edges set the limit: below CRF 26, each step costs about 40 % more bytes for 0.3 dB. The presets
are at that knee: `small` before quality drops quickly, `high` where more bytes stop paying off.
x265 took about 10 s for the 90 frames (4 threads), the built-in encoder about 35 s.

## Animations and events

Without `animations` the file has one animation, `main`, which repeats, over the whole comp (or
the work area). To put several in one file, name them:

```json
{"cmd": "file.exportWvap", "params": {"path": "royal.wvap", "animations": [
  {"key": "intro", "firstFrame": 0, "lastFrame": 29, "next": "idle"},
  {"key": "idle", "firstFrame": 30, "lastFrame": 119, "loop": true},
  {"key": "outro", "firstFrame": 120, "lastFrame": 149}
]}}
```

| Field | |
|---|---|
| `key` | What the app plays the animation by: 1 to 64 of `A-Z a-z 0-9 _ . -`, unique in the file |
| `firstFrame`, `lastFrame` | Comp frames, both included |
| `loop` | Whether the animation repeats (default false). The app may override it |
| `next` | The animation that follows when this one ends without looping. A chain of `next` that comes back on itself without a `loop` is an error |

Or mark them in the Timeline and pass `"animations": "markers"`: every comp marker with a
duration and a comment is an animation. The comment is the key, then optionally `loop` and
`next=<key>`: `intro next=idle`, `idle loop`.

The file holds the frames of its animations: ranges that overlap or touch are stored once, and
frames that no animation uses (and their audio) are left out. Each animation starts a chunk.

**Events** are named moments the player reports to the app when the playhead passes them (a
sound cue, a shake, a banner). Mark them with comp markers **without** a duration commented
`event:<name>` (`event:impact`); they are read by default. Or pass `events: [{frame, name}]`.
Names follow the key rules; an event outside every animation is an error.

## Slots

A layer named `{{key}}` is a slot: `{{avatar}}`, `{{name}}`. It is not rendered into the video;
the app draws its own picture or text there.

- A **text layer** is a text slot; any other layer with pixels (a solid, footage, a precomp, a
  shape layer) is an image slot (`fit: cover`).
- The **box** is the layer's source size, a text layer's paragraph box or the bounds of its
  placeholder text, or a shape layer's bounds.
- Per frame, the layer's transform (parenting included) and opacity become the slot track. The
  slot is drawn only on frames where the layer is active and visible.
- The layer's **masks and track matte** become the slot's mask: a grey region in the video,
  per frame, over the box (a circle for an avatar, a part of the animation that passes in
  front). Without them the mask is `null` and the box is fully visible.
- A slot below every rendered layer is drawn **below** the video; any other is drawn above it.
- A text slot takes its style from the text layer: size, weight (from the font style name),
  fill colour, alignment, stroke, and the shadow of a Drop Shadow effect or layer style. Text
  shrinks to 60 % to fit, then is cut with an ellipsis; a paragraph box allows as many lines as
  fit, point text one per placeholder line.

Slot layers must be 2D.

## Keys

`.wvap` files use the same keys as `.wanim`: the official key from the settings folder
(`file.setWanimKey`), or the one built in with `EFFECTCRAFT_WANIM_OFFICIAL_KEY`, or a custom
`key`. The file key is derived with another HKDF label (`wvap/v1/aes-256-gcm`), so a `.wvap`
and a `.wanim` never share a file key. See [Keys](wanim.md#keys).

## Parameters

| Parameter | Default | |
|---|---|---|
| `path` | (asked) | The `.wvap` file to write |
| `comp` | the active comp | Id or name |
| `animations` | one animation, `main` | A list of `{key, firstFrame, lastFrame, loop?, next?}`, or `"markers"` |
| `events` | `"markers"` | A list of `{frame, name}`, or `"markers"` (comp markers commented `event:<name>`) |
| `quality` | `balanced` | `small`, `balanced` or `high` |
| `crf` | from `quality` | x265 CRF or built-in QP, 0 to 51 |
| `encoder` | `auto` | `auto` (x265 when installed), `x265` or `builtin` |
| `x265` | found on `PATH` | Path of the x265 program |
| `scale` | 1 | Video size relative to the canvas, above 0, at most 1 |
| `alphaScale` | 0.5 | Alpha region size relative to the colour region: 0.5 or 1 |
| `everyNthFrame` | 1 | Keep every n-th frame; the file's frame rate is divided by n |
| `workArea` | false | Export the work area (not together with `animations`) |
| `chunkSeconds` | 2 | Chunk length: longer chunks are smaller, shorter ones start sooner on a slow network |
| `audioKbps` | 64 | Opus bit rate; 0 leaves the audio out |
| `key` | the official key | A custom key, 64 hexadecimal characters |

The export renders on the CPU renderer, so every machine writes the same pixels.
