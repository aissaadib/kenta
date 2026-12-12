# Changelog

All notable changes to Kenta are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions use
[Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.2.1] - 2026-12-12

### Added

- Appearance Studio: one global wallpaper behind every tab, panel, menu and
  dialog. PNG, JPEG and WebP originals up to 48 MB are copied into Kenta's
  managed folder without re-encoding. Cover, contain, fill and center framing,
  focal X/Y, zoom, dimming and optional blur are persisted in `appearance.json`
  and survive preset changes.
- Adaptive wallpaper palette: a deterministic palette derived once from a 96×96
  downsample, cached with the wallpaper and exposed as the full semantic token
  set. Preset-colors and wallpaper-colors modes, plus an optional manual accent.
- Semantic material tokens for the root canvas, sidebar, navigation, panels,
  menus, dialogs, inputs, hover and selected states. Immersive, Balanced and
  Readable transparency modes, a manual surface-opacity slider, an optional
  minimum-readability safeguard, and a contrast-aware scrim. Ink colours are
  chosen for WCAG contrast on both light and dark wallpapers.
- Solid and gradient preset canvases now behave like a wallpaper: the canvas
  stays behind every surface and the interface becomes translucent over it. A
  per-theme Show through switch keeps panels opaque, and High Contrast defaults
  to opaque.
- A single fixed wallpaper layer with a 650 ms crossfade and reduced-motion
  handling. Small floating surfaces get a backdrop blur; large screens do not,
  so the wallpaper stays sharp and recording is unaffected.

### Changed

- Recording now uses the NVENC recording/archiving profile instead of a
  streaming one: B-frames, both adaptive-quantisation modes, a full-resolution
  first pass for the quality tier and a QP ceiling of 28. `-cq` is no longer
  used, because on the shipped FFmpeg build it overrode the bitrate target (a
  12 Mbps request produced 41 Mbps on a static desktop). Measured result at
  1080p60: 2700 frames, exactly 60 fps, 45.000 s and no frame interval above
  25 ms in a saved clip.
- The CPU encoder no longer discards B-frames and reference frames for the
  latency of a consumer that does not exist.
- Graphics Capture frames now reach NVENC as BGRA, so the GPU converts colour
  instead of a CPU pass over every 1080p frame.
- The default bitrate is 22 Mbps at 1080p60 instead of 12 Mbps.
- The appearance schema is now 2. A legacy active-theme background image is
  migrated once into the global wallpaper, and the theme background remains the
  preset canvas fallback. Imported references outside the managed asset folder
  are rejected or dropped.
- `.kenta-theme` exports omit the wallpaper unless the user explicitly confirms
  including it.
- Appearance state is read from disk before the first paint, so a fast launch
  cannot show the default theme or hide the wallpaper until a reload.
- Wallpaper saves validate that the file is a decodable image, not merely that
  the path exists. Unreadable files are removed and the preset canvas returns.

### Fixed

- Generate palette now produces five options in one image decode. Each press
  previews the next option, **Apply palette** keeps the current one and clears the
  batch, and the next press resumes after it. The first press skips the palette
  that is already active, so it always produces a visible change. Generation
  switches Wallpaper colors to **From wallpaper** and enables **Adaptive
  palette**, so the colors apply immediately instead of only being cached.
  Choosing **From wallpaper** also enables the adaptive palette when an image is
  active.

## [0.2.0] - 2026-11-07

### Added

- Settings: any WAV, MP3, OGG, FLAC, M4A, AAC or Opus file can be used as the
  clip cue. It is converted to mono 16-bit WAV (capped at 8 seconds) on import,
  with a **Test sound** button, a volume slider, and a one-click return to the
  built-in cues. The cue is stored on the active theme, so the Appearance
  Studio and Settings always agree.

- Music: a local library that references your own files, FFprobe metadata and
  embedded artwork, search and sorting, a persistent player with shuffle and
  repeat, a queue with reordering, and playlists that never move the originals.
  Playback lives above the navigation, so it survives switching sections,
  minimising and hiding to the tray.
- Appearance Studio: a semantic theme-token system applied live through CSS
  custom properties, seven built-in presets, a colour editor with WCAG contrast
  warnings and one-click fixes, typography, density, corner, sidebar, scale and
  motion controls, solid/gradient/image backgrounds, icon packs, custom window
  and tray icons, per-event sound cues with imported sounds, undo/redo, and
  `.kenta-theme` import and export with validation.

### Changed

- Settings: choosing between the wake phrase plus command and the command
  alone is a **Two words / One word** tab pair instead of a switch, and the
  hint spells out the phrases the selected mode requires.
- The release build is leaner: the unused `staticlib` artifact and duplicate
  FFmpeg/FFprobe sidecar copies are gone, and dependency debug symbols are no
  longer kept in development builds.
- The old theme colours from `settings.json` are imported once into a custom
  theme; recordings, clips and Google Drive data are untouched.
- Chrome that previously hardcoded colours (danger buttons, warning counts,
  switches, media surfaces, scrollbars) now reads theme tokens.

## [0.1.0] - 2026-11-06

First public Windows release.

### Added

- Rolling replay buffer with configurable window and manual recording.
- Global save and start/stop hotkeys registered through Windows.
- Clip library with thumbnails, search, sort, preview, rename, and delete.
- Built-in editor with trim, reorder, audio track controls, and export.
- Windows Graphics Capture with a GDI fallback.
- NVENC and CPU x264 encoding through a bundled FFmpeg build.
- Microphone and desktop loopback audio capture.
- Optional Windows SAPI voice clipping.
- Google Drive: desktop OAuth, resumable uploads, retry, cancel, direct
  "Save to Google Drive", and local-plus-Drive default saves.
- Per-user NSIS installer with Start Menu shortcut and uninstaller.
- FFmpeg and third-party notices included in the installed application.

### Known limitations

- Installer is unsigned; SmartScreen warnings are expected.
- No automatic updater.
- Capture performance depends on the display, encoder, and hardware.
- Google Drive access depends on the OAuth consent screen configuration.
