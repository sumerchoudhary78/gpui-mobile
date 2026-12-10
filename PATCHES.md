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
