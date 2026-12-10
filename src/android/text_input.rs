//! UI-thread IME events are queued, then applied on GPUI's native thread.

use gpui::{
    DispatchEventResult, KeyDownEvent, Keystroke, Modifiers, PlatformInput, PlatformInputHandler,
};
use parking_lot::Mutex;
use std::{
    cell::RefCell,
    collections::VecDeque,
    ops::Range,
    rc::Rc,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

static SESSION: AtomicU64 = AtomicU64::new(0);
static COMPOSING: AtomicBool = AtomicBool::new(false);
static EVENTS: Mutex<VecDeque<ImeEvent>> = Mutex::new(VecDeque::new());
/// What the Java proxy EditText holds, as far as we know —
/// its last report, or the state we last pushed to it. `None` right after a new session:
/// Java starts commit-only (kinds 0-3) and switches to mirroring on our first push, which
/// only happens for a field whose text can be read.
static MIRROR: Mutex<Option<Mirror>> = Mutex::new(None);

/// `GpuiInputActivity.nativeImeSync`: the proxy's full state after an IME batch.
pub(super) const KIND_SYNC: i32 = 6;

pub(super) struct ImeEvent {
    pub session: u64,
    pub kind: i32,
    pub text: String,
    pub start: usize,
    pub end: usize,
    /// Set for [`KIND_SYNC`].
    pub sync: Option<ImeSync>,
}

/// The proxy EditText after an IME batch. Offsets are UTF-16, as GPUI's input handler uses.
pub(super) struct ImeSync {
    /// Echoed back with pushes, so Java can drop a push that predates its newer edits.
    pub seq: i32,
    /// The proxy text this edit started from.
    pub base: String,
    pub text: String,
    pub selection: Range<usize>,
    pub composing: Option<Range<usize>>,
}

struct Mirror {
    session: u64,
    seq: i32,
    text: String,
    selection: Range<usize>,
}

pub(super) fn new_session() -> u64 {
    let session = SESSION.fetch_add(1, Ordering::AcqRel) + 1;
    EVENTS.lock().clear();
    *MIRROR.lock() = None;
    COMPOSING.store(false, Ordering::Release);
    session
}

pub(super) fn enqueue(event: ImeEvent) {
    if event.session == SESSION.load(Ordering::Acquire) {
        EVENTS.lock().push_back(event);
        crate::mark_text_input_dirty();
    }
}

pub(super) fn drain(
    slot: &Rc<RefCell<Option<PlatformInputHandler>>>,
    input: &mut dyn FnMut(PlatformInput) -> DispatchEventResult,
) {
    let events = std::mem::take(&mut *EVENTS.lock());
    for event in events {
        if event.session != SESSION.load(Ordering::Acquire) {
            continue;
        }
        if event.kind == 5 {
            // The user hid the keyboard (back) but the input keeps focus: unlike 4 this
            // is not an Escape, which would close whatever owns the field (a search
            // overlay, with its query). See `jni::keyboard_hidden_by_user`.
            finish_composition(slot);
            super::jni::keyboard_hidden_by_user();
            continue;
        }
        if event.kind == 4 {
            finish_composition(slot);
            input(PlatformInput::KeyDown(KeyDownEvent {
                keystroke: Keystroke {
                    key: "escape".into(),
                    key_char: None,
                    modifiers: Modifiers::default(),
                },
                is_held: false,
                prefer_character_input: false,
            }));
            continue;
        }
        // No RefCell borrow spans a GPUI update (which may replace the handler).
        let Some(mut handler) = slot.borrow_mut().take() else {
            if let Some(sync) = &event.sync {
                forward_legacy_sync(sync, |text| {
                    crate::dispatch_text_input(text);
                });
                record_mirror(event.session, sync);
                continue;
            }
            forward_legacy_text(event.kind, &event.text, event.start, |text| {
                crate::dispatch_text_input(text);
            });
            continue;
        };
        if let Some(sync) = &event.sync {
            apply_sync(&mut handler, sync);
            record_mirror(event.session, sync);
        }
        match event.kind {
            0 => {
                COMPOSING.store(true, Ordering::Release);
                handler.replace_and_mark_text_in_range(
                    None,
                    &event.text,
                    Some(event.start..event.end),
                );
            }
            1 => {
                COMPOSING.store(false, Ordering::Release);
                handler.replace_text_in_range(None, &event.text);
                handler.unmark_text();
            }
            2 | 3 => {
                if let Some(selection) = handler.selected_text_range(false) {
                    let mut adjusted = None;
                    if let Some(text) = handler.text_for_range(0..usize::MAX, &mut adjusted) {
                        let range = deletion_range(
                            &text,
                            selection.range,
                            event.start,
                            event.end,
                            event.kind == 3,
                        );
                        handler.replace_text_in_range(Some(range), "");
                    }
                }
            }
            _ => {}
        }
        let mut current = slot.borrow_mut();
        if current.is_none() {
            *current = Some(handler);
        }
    }
}

/// The focused field's whole text and selection (UTF-16), as GPUI's input handler sees it.
fn field_state(handler: &mut PlatformInputHandler) -> Option<(String, Range<usize>)> {
    let selection = handler.selected_text_range(false)?.range;
    let mut adjusted = None;
    let text = handler.text_for_range(0..usize::MAX, &mut adjusted)?;
    Some((text, selection.start.min(selection.end)..selection.start.max(selection.end)))
}

fn record_mirror(session: u64, sync: &ImeSync) {
    *MIRROR.lock() = Some(Mirror {
        session,
        seq: sync.seq,
        text: sync.text.clone(),
        selection: sync.selection.clone(),
    });
}

/// Apply the proxy's edit to the field.
///
/// Normally the field still holds the proxy's `base`, so the edit is the exact UTF-16
/// difference `base → text`, and the proxy's composing span becomes the field's marked
/// text. If the field changed meanwhile (programmatic edit, input it rejected) or cannot
/// be read, only the inserted text is replayed at the field's cursor, and [`reconcile`]
/// then resyncs the proxy from a readable field.
fn apply_sync(handler: &mut PlatformInputHandler, sync: &ImeSync) {
    let current = field_state(handler).map(|(text, _)| text);
    let base: Vec<u16> = sync.base.encode_utf16().collect();
    let new: Vec<u16> = sync.text.encode_utf16().collect();
    let (old_range, new_range) = utf16_diff(&base, &new);
    let replacement = String::from_utf16_lossy(&new[new_range.clone()]);
    let marked = handler.marked_text_range();

    if current.as_ref() != Some(&sync.base) {
        if marked.is_some() {
            handler.unmark_text();
        }
        COMPOSING.store(false, Ordering::Release);
        if !replacement.is_empty() {
            handler.replace_text_in_range(None, &replacement);
        }
        return;
    }

    let composing = sync
        .composing
        .clone()
        .filter(|composing| composing.start < composing.end && composing.end <= new.len());
    let Some(composing) = composing else {
        if !old_range.is_empty() || !new_range.is_empty() {
            handler.replace_text_in_range(Some(old_range), &replacement);
        }
        if marked.is_some() {
            handler.unmark_text();
        }
        COMPOSING.store(false, Ordering::Release);
        set_selection(handler, &sync.selection);
        return;
    };

    let composed = String::from_utf16_lossy(&new[composing.clone()]);
    // The selection inside the composition, relative to its start, as GPUI expects.
    let relative = (composing.start <= sync.selection.start
        && sync.selection.end <= composing.end)
        .then(|| sync.selection.start - composing.start..sync.selection.end - composing.start);
    // The usual keystroke: the edit stays inside the marked text, which keeps its start.
    let within_marked = marked.as_ref().filter(|marked| {
        marked.start == composing.start
            && marked.start <= old_range.start
            && old_range.end <= marked.end
            && composing.start <= new_range.start
            && new_range.end <= composing.end
            && composing.end as isize - marked.end as isize
                == new.len() as isize - base.len() as isize
    });
    if let Some(marked) = within_marked {
        handler.replace_and_mark_text_in_range(Some(marked.clone()), &composed, relative.clone());
    } else {
        // The composition moved (a new word, or the keyboard re-opened an old one).
        if marked.is_some() {
            handler.unmark_text();
        }
        if !old_range.is_empty() || !new_range.is_empty() {
            handler.replace_text_in_range(Some(old_range), &replacement);
        }
        handler.replace_and_mark_text_in_range(Some(composing), &composed, relative.clone());
    }
    COMPOSING.store(true, Ordering::Release);
    if relative.is_none() {
        set_selection(handler, &sync.selection);
    }
}

fn set_selection(handler: &mut PlatformInputHandler, selection: &Range<usize>) {
    let current = handler
        .selected_text_range(false)
        .map(|selection| selection.range.start.min(selection.range.end)..selection.range.start.max(selection.range.end));
    if current.as_ref() != Some(selection) {
        handler.set_selected_text_range(selection.clone());
    }
}

/// Push the field's state to the proxy when it differs from what the proxy holds: a new
/// session (the proxy starts empty), another field focused, a tap moved the cursor, the
/// field rejected or normalized input, or the app edited it.
///
/// Runs after each frame is drawn: drawing is what installs a newly focused field's handler,
/// and GPUI does not restart the keyboard when focus moves straight between two fields.
pub(super) fn reconcile(slot: &Rc<RefCell<Option<PlatformInputHandler>>>) {
    if !super::jni::keyboard_shown() || !EVENTS.lock().is_empty() {
        return;
    }
    let Some(mut handler) = slot.borrow_mut().take() else {
        return;
    };
    let session = SESSION.load(Ordering::Acquire);
    let mut push = None;
    let state = field_state(&mut handler);
    // Java is mirroring the previous field and this one cannot be read: it would send edits
    // against the old text. Start a new session, which is commit-only again.
    let stale_mirror = state.is_none()
        && MIRROR
            .lock()
            .as_ref()
            .is_some_and(|mirror| mirror.session == session);
    if let Some((text, selection)) = state {
        let mut mirror = MIRROR.lock();
        let known = mirror.as_ref().filter(|mirror| mirror.session == session);
        // A first push mid-word would unmark the field while Java is still sending that
        // word as commit-only updates, duplicating it. Wait for the commit.
        let mid_word = known.is_none() && COMPOSING.load(Ordering::Acquire);
        if !mid_word && known.is_none_or(|mirror| mirror.text != text || mirror.selection != selection) {
            let seq = known.map_or(0, |mirror| mirror.seq);
            *mirror = Some(Mirror {
                session,
                seq,
                text: text.clone(),
                selection: selection.clone(),
            });
            push = Some((seq, text, selection));
        }
    }
    if push.is_some() && handler.marked_text_range().is_some() {
        // The proxy drops its composition when it takes our state; so does the field.
        handler.unmark_text();
        COMPOSING.store(false, Ordering::Release);
    }
    {
        let mut current = slot.borrow_mut();
        if current.is_none() {
            *current = Some(handler);
        }
    }
    if let Some((seq, text, selection)) = push {
        super::jni::sync_keyboard_state(session, seq, &text, selection);
    }
    if stale_mirror {
        super::jni::reset_keyboard_composition();
    }
}

/// The changed span between two UTF-16 texts: `(range in old, range in new)`, after their
/// common prefix and suffix. Never splits a surrogate pair.
fn utf16_diff(old: &[u16], new: &[u16]) -> (Range<usize>, Range<usize>) {
    let is_high = |unit: u16| (0xD800..0xDC00).contains(&unit);
    let is_low = |unit: u16| (0xDC00..0xE000).contains(&unit);
    let mut prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    if prefix > 0 && is_high(old[prefix - 1]) {
        prefix -= 1;
    }
    let max_suffix = old.len().min(new.len()) - prefix;
    let mut suffix = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take(max_suffix)
        .take_while(|(a, b)| a == b)
        .count();
    if suffix > 0 && is_low(old[old.len() - suffix]) {
        suffix -= 1;
    }
    (prefix..old.len() - suffix, prefix..new.len() - suffix)
}

/// [`forward_legacy_text`] for a sync report: commits insert, deletions send backspaces.
fn forward_legacy_sync(sync: &ImeSync, mut dispatch: impl FnMut(&str)) {
    if sync.composing.is_some() {
        return;
    }
    let base: Vec<u16> = sync.base.encode_utf16().collect();
    let new: Vec<u16> = sync.text.encode_utf16().collect();
    let (old_range, new_range) = utf16_diff(&base, &new);
    for _ in String::from_utf16_lossy(&base[old_range]).chars() {
        dispatch("\x08");
    }
    let inserted = String::from_utf16_lossy(&new[new_range]);
    if !inserted.is_empty() {
        dispatch(&inserted);
    }
}

pub(super) fn finish_composition(slot: &Rc<RefCell<Option<PlatformInputHandler>>>) {
    if !COMPOSING.swap(false, Ordering::AcqRel) {
        return;
    }
    let handler = slot.borrow_mut().take();
    if let Some(mut handler) = handler {
        handler.unmark_text();
        let mut current = slot.borrow_mut();
        if current.is_none() {
            *current = Some(handler);
        }
    }
    super::jni::reset_keyboard_composition();
}

/// Keep the original TextInput callback contract for clients without a platform
/// input handler. Its backspace sentinel deletes one character per callback;
/// exact UTF-16 ranges and forward deletion require PlatformInputHandler.
fn forward_legacy_text(kind: i32, text: &str, before: usize, mut dispatch: impl FnMut(&str)) {
    match kind {
        1 => dispatch(text),
        2 | 3 => {
            for _ in 0..before {
                dispatch("\x08");
            }
        }
        _ => {}
    }
}

/// Android offers deletion in either UTF-16 units or Unicode code points.
/// Round UTF-16 endpoints outwards so a surrogate pair is never split.
fn deletion_range(
    text: &str,
    selection: std::ops::Range<usize>,
    before: usize,
    after: usize,
    code_points: bool,
) -> std::ops::Range<usize> {
    let mut boundaries = vec![0];
    for ch in text.chars() {
        boundaries.push(boundaries.last().unwrap() + ch.len_utf16());
    }
    let length = *boundaries.last().unwrap();
    if code_points {
        let start_index = boundaries.partition_point(|offset| *offset < selection.start);
        let end_index = boundaries.partition_point(|offset| *offset < selection.end);
        boundaries[start_index.saturating_sub(before)]
            ..boundaries[end_index.saturating_add(after).min(boundaries.len() - 1)]
    } else {
        let start = selection.start.saturating_sub(before);
        let end = selection.end.saturating_add(after).min(length);
        let start_index = boundaries
            .partition_point(|offset| *offset <= start)
            .saturating_sub(1);
        let end_index = boundaries.partition_point(|offset| *offset < end);
        boundaries[start_index]..boundaries[end_index]
    }
}

#[cfg(test)]
mod mirror_tests {
    use super::{forward_legacy_sync, utf16_diff, ImeSync};

    fn diff(old: &str, new: &str) -> (std::ops::Range<usize>, std::ops::Range<usize>) {
        let old: Vec<u16> = old.encode_utf16().collect();
        let new: Vec<u16> = new.encode_utf16().collect();
        utf16_diff(&old, &new)
    }

    #[test]
    fn diff_finds_the_changed_span() {
        assert_eq!(diff("hello", "hello"), (5..5, 5..5));
        assert_eq!(diff("hel", "hell"), (3..3, 3..4));
        assert_eq!(diff("hello world", "hello"), (5..11, 5..5));
        assert_eq!(diff("namaste", "नमस्ते"), (0..7, 0..6));
        assert_eq!(diff("aaa", "aaaa"), (3..3, 3..4));
        assert_eq!(diff("", "राम"), (0..0, 0..3));
    }

    #[test]
    fn diff_never_splits_surrogate_pairs() {
        // 😀 and 😃 share their high surrogate.
        assert_eq!(diff("a😀", "a😃"), (1..3, 1..3));
        assert_eq!(diff("😀b", "😃b"), (0..2, 0..2));
    }

    #[test]
    fn legacy_sync_replays_commits_and_deletions() {
        let mut received = Vec::new();
        let sync = |base: &str, text: &str, composing| ImeSync {
            seq: 1,
            base: base.into(),
            text: text.into(),
            selection: 0..0,
            composing,
        };
        forward_legacy_sync(&sync("ab", "abc", None), |t| received.push(t.to_owned()));
        forward_legacy_sync(&sync("abc", "ab", None), |t| received.push(t.to_owned()));
        forward_legacy_sync(&sync("ab", "abx", Some(2..3)), |t| received.push(t.to_owned()));
        assert_eq!(received, vec!["c", "\x08"]);
    }
}

#[cfg(test)]
mod tests {
    use super::{deletion_range, forward_legacy_text};
    #[test]
    fn legacy_inputs_receive_commits_and_backspace_sentinels() {
        let mut received = Vec::new();
        for (kind, text, before) in [(0, "ni", 0), (1, "你", 0), (2, "", 1), (3, "", 2)] {
            forward_legacy_text(kind, text, before, |text| received.push(text.to_owned()));
        }
        assert_eq!(received, vec!["你", "\x08", "\x08", "\x08"]);
    }

    #[test]
    fn deletion_preserves_surrogate_pairs() {
        assert_eq!(deletion_range("你😀好", 3..3, 1, 0, false), 1..3);
        assert_eq!(deletion_range("你😀好", 1..1, 0, 1, false), 1..3);
        assert_eq!(deletion_range("你😀好", 3..3, 2, 0, true), 0..3);
        assert_eq!(deletion_range("你😀好", 1..1, 0, 2, true), 1..4);
        assert_eq!(deletion_range("你😀好", 0..0, 99, 99, true), 0..4);
    }
}
