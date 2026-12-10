# Patches on top of longbridge/gpui-mobile

Base: `7548ebc4b24f00494af9976af8852c7163ded9ce`. Changed places are marked `LOCAL PATCH`
where practical. Java paths are relative to
`example/android/gradle/app/src/main/java/dev/gpui/mobile/`.

## Proxy EditText mirrors the focused field

The hidden `EditText` was cleared after every committed word, so keyboards always saw an empty
field and showed no suggestion strip, next-word predictions or Hindi transliteration candidates.

- `src/android/text_input.rs`: new IME event `KIND_SYNC` (full proxy state after a batch: base
  text, text, selection, composing span, sequence number). `apply_sync` applies the UTF-16 diff
  and marks the composing span; `reconcile` pushes the field's real text and selection back to
  the proxy when they differ.
- `src/android/jni.rs`: `nativeImeSync` JNI entry, `sync_keyboard_state`, `keyboard_shown`.
- `src/android/host.rs`: `ImeEvent` gained a `sync` field.
- `GpuiInputActivity.java`: the Java half of the protocol, auto-correct and sentence-caps input
  flags, and digits sent as key events by number keyboards are committed like typed text.

## High refresh rate

- `src/android/window.rs`: `CHANGE_FRAME_RATE_ALWAYS` instead of `ONLY_IF_SEAMLESS`.
- `GpuiInputActivity.java`: `preferHighestRefreshRate` sets `preferredDisplayModeId`.

## Render thread priority, grayscale text

Measured on a Snapdragon 730G phone (60 Hz) scrolling a long list: 39-50 % of frames missed a
vsync before, 0-2 % after.

- `src/android/frame_source.rs`: `promote_render_thread` (nice -8, highest-clocked cores).
- `src/android/window.rs`: `is_subpixel_rendering_supported` returns `false`.

## Keyboard and insets

- `src/android/jni.rs`: `keyboard_shown` is public, so an app can tell the keyboard's "Done"
  from the system Back button.
- `src/android/window.rs`: render once when the insets change, so no blank gap stays after the
  keyboard closes.

## Activity re-created in a live process

- `GpuiActivity.java`: GPUI can only start once per process, so a re-created activity restarts
  the process instead of showing a dead screen. In-memory state is lost.

## Mirroring: delete requests, unreadable fields, field switching

- The Java proxy starts commit-only (upstream behaviour) and switches to mirroring on the first
  state pushed from Rust, so a field whose text cannot be read still receives typing.
- Backspace with nothing before the cursor is still delivered to the app.
- The field is re-read after paint, and the proxy is reset when focus moves to another field.

## Port to official GPUI 0.3.0

- `Cargo.toml`: `gpui-pre` -> `gpui` 0.3.0, `gpui-pre-wgpu` -> `gpui_renderer_wgpu` 0.3.0. Needs
  Rust 1.100. The `offscreen` feature no longer builds (it needed the patched renderer in
  `vendor/`).
- `src/android/window.rs`: `WgpuContext::new` takes a surface config; `FallbackAtlas` gained
  `remove_where`, `texture_bytes` and `take_glyphs_invalidated`.
- `src/android/platform.rs`: `RobotoFallback`. GPUI panics when neither a font nor anything in
  its fallback list is installed, and Android has none of that list.
- `src/android/platform.rs`: `flush_main_thread_tasks` no longer holds `state` while running
  tasks. GPUI now opens the window from a task, which locked `state` again and hung on a black
  screen.

Only Android was built and tried. The iOS code and the example app have not been built against
official GPUI.
