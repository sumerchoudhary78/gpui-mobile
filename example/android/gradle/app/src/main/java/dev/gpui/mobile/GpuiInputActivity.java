package dev.gpui.mobile;

import android.app.NativeActivity;
import android.content.pm.PackageManager;
import android.os.Bundle;
import android.text.Editable;
import android.text.InputType;
import android.text.Selection;
import android.text.TextWatcher;
import android.view.KeyEvent;
import android.view.ViewGroup;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputConnectionWrapper;
import android.view.inputmethod.InputMethodManager;
import android.widget.EditText;

/**
 * NativeActivity with a UI-thread InputConnection for multistage IMEs.
 *
 * <p>LOCAL PATCH: the hidden {@link InputProxy} mirrors the focused GPUI
 * field — its whole text and selection — instead of holding only the word being composed.
 * Keyboards read the text around the cursor to offer suggestions, next-word predictions and
 * Hindi transliteration; with an always-empty proxy they showed no suggestion strip at all.
 *
 * <p>A field starts in the commit-only protocol: each word is forwarded and the proxy cleared.
 * It switches to mirroring on the first {@link #gpuiSyncState}, which Rust sends only once it
 * has read the field. Fields whose text cannot be read stay commit-only.
 *
 * <p>Mirroring protocol (see src/android/text_input.rs):
 * <ul>
 *   <li>Java → Rust {@code nativeImeSync}: after each IME batch, the proxy's text before
 *       ({@code base}) and after the edit, its selection and composing span, tagged with a
 *       per-session sequence number.</li>
 *   <li>Rust → Java {@link #gpuiSyncState}: the field's real text and selection, when they
 *       differ from what Java last reported (field switched, cursor tapped, input rejected or
 *       normalized, programmatic edit). Ignored unless it answers Java's latest sequence
 *       number, so it never overwrites typing that Rust has not seen yet.</li>
 *   <li>{@code nativeIme} kinds 4 (IME "done" → Escape) and 5 (back hid the keyboard).</li>
 * </ul>
 */
public class GpuiInputActivity extends NativeActivity {
    private InputProxy input;

    @Override protected void onCreate(Bundle state) {
        // NativeActivity's dlopen alone does not register JNI native methods.
        try {
            String library = getPackageManager().getActivityInfo(getComponentName(),
                    PackageManager.GET_META_DATA).metaData.getString("android.app.lib_name");
            if (library != null) System.loadLibrary(library);
        } catch (PackageManager.NameNotFoundException error) {
            throw new IllegalStateException(error);
        }
        super.onCreate(state);
        preferHighestRefreshRate();
    }

    /**
     * LOCAL PATCH: pin the window to the display's fastest mode at the
     * current resolution (120/144 Hz panels). `ANativeWindow_setFrameRate` on the Rust side
     * is only a vote, and several OEMs (Samsung, Xiaomi) keep NativeActivity surfaces at
     * 60 Hz unless the window names a display mode. GPUI still draws only on demand, so an
     * idle screen sends no frames; the system's own idle/thermal policy can still lower it.
     */
    private void preferHighestRefreshRate() {
        android.view.Display display = getWindowManager().getDefaultDisplay();
        if (display == null) return;
        android.view.Display.Mode current = display.getMode();
        android.view.Display.Mode best = current;
        for (android.view.Display.Mode mode : display.getSupportedModes()) {
            if (mode.getPhysicalWidth() == current.getPhysicalWidth()
                    && mode.getPhysicalHeight() == current.getPhysicalHeight()
                    && mode.getRefreshRate() > best.getRefreshRate()) {
                best = mode;
            }
        }
        android.view.WindowManager.LayoutParams params = getWindow().getAttributes();
        params.preferredDisplayModeId = best.getModeId();
        params.preferredRefreshRate = best.getRefreshRate();
        getWindow().setAttributes(params);
        android.util.Log.i("GpuiInputActivity", "preferred display mode " + best.getModeId()
                + " @ " + best.getRefreshRate() + " Hz");
    }

    public void gpuiShowKeyboard(int keyboardType, long session) {
        runOnUiThread(() -> {
            if (input == null) {
                input = new InputProxy();
                input.setAlpha(0f);
                input.setPadding(0, 0, 0, 0);
                addContentView(input, new ViewGroup.LayoutParams(1, 1));
            }
            input.reset(session);
            int type = InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_MULTI_LINE;
            switch (keyboardType) {
                case 1: type = InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_EMAIL_ADDRESS; break;
                case 2: type = InputType.TYPE_CLASS_PHONE; break;
                case 3: type = InputType.TYPE_CLASS_NUMBER; break;
                case 4: type = InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_URI; break;
                case 5: type = InputType.TYPE_CLASS_NUMBER | InputType.TYPE_NUMBER_FLAG_DECIMAL; break;
            }
            input.setInputType(type);
            input.plainText = keyboardType < 1 || keyboardType > 5;
            input.setImeOptions(EditorInfo.IME_FLAG_NO_EXTRACT_UI);
            input.requestFocus();
            InputMethodManager imm = (InputMethodManager) getSystemService(INPUT_METHOD_SERVICE);
            imm.restartInput(input);
            imm.showSoftInput(input, InputMethodManager.SHOW_IMPLICIT);
        });
    }

    public void gpuiHideKeyboard(long session) {
        runOnUiThread(() -> {
            if (input == null) return;
            input.reset(session);
            InputMethodManager imm = (InputMethodManager) getSystemService(INPUT_METHOD_SERVICE);
            imm.hideSoftInputFromWindow(input.getWindowToken(), 0);
            input.clearFocus();
        });
    }

    public void gpuiResetComposition(long session) {
        runOnUiThread(() -> {
            if (input == null) return;
            input.reset(session);
            ((InputMethodManager) getSystemService(INPUT_METHOD_SERVICE)).restartInput(input);
        });
    }

    /** Rust → Java: the focused field's real text and selection (UTF-16 offsets). */
    public void gpuiSyncState(long session, int seq, String text, int selStart, int selEnd) {
        runOnUiThread(() -> {
            if (input == null) return;
            input.applyState(session, seq, text, selStart, selEnd);
        });
    }

    private final class InputProxy extends EditText {
        private long session;
        private int depth;
        /** Bumped for every state reported to Rust; Rust echoes the last one it applied. */
        private int seq;
        /** The proxy state Rust was last told about (or that Rust pushed). */
        private String lastText = "";
        private int lastSelStart, lastSelEnd, lastCompStart = -1, lastCompEnd = -1;
        /** Whether the proxy holds the field's text (see the class comment). */
        private boolean mirrored;
        /** Commit-only protocol: whether the field has marked text. */
        private boolean marked;
        private boolean plainText;

        InputProxy() {
            super(GpuiInputActivity.this);
            addTextChangedListener(new TextWatcher() {
                public void beforeTextChanged(CharSequence s, int start, int count, int after) {}
                public void onTextChanged(CharSequence s, int start, int before, int count) {}
                public void afterTextChanged(Editable text) {
                    // Hardware keyboards edit the widget directly, outside its
                    // InputConnection. IME mutations are batched by depth below.
                    if (depth == 0) { depth++; endEdit(); }
                }
            });
        }

        /** Nothing left to delete here, and no edit that Rust has not been told about. */
        private boolean nothingBeforeCursor() {
            Editable text = getText();
            return !marked && lastSelStart == 0 && lastSelEnd == 0
                    && Selection.getSelectionStart(text) <= 0 && Selection.getSelectionEnd(text) <= 0
                    && lastText.contentEquals(text);
        }

        /**
         * A backspace the proxy cannot express as an edit goes to the field as a delete
         * request, so the app still sees it on an empty field or at the start of one.
         */
        private boolean forwardDelete(int kind, int before, int after) {
            if (!nothingBeforeCursor()) return false;
            if (getText().length() != 0 && (before <= 0 || after != 0)) return false;
            nativeIme(session, kind, "", before, after);
            return true;
        }

        @Override public boolean onKeyDown(int code, KeyEvent event) {
            if (code == KeyEvent.KEYCODE_DEL && forwardDelete(3, 1, 0)) return true;
            return super.onKeyDown(code, event);
        }

        void reset(long nextSession) {
            depth++;
            getText().clear();
            session = nextSession;
            seq = 0;
            lastText = "";
            lastSelStart = lastSelEnd = 0;
            lastCompStart = lastCompEnd = -1;
            if (mirrored && plainText) {
                setInputType(getInputType() & ~(InputType.TYPE_TEXT_FLAG_AUTO_CORRECT
                        | InputType.TYPE_TEXT_FLAG_CAP_SENTENCES));
            }
            mirrored = marked = false;
            depth = 0;
        }

        void applyState(long forSession, int forSeq, String text, int selStart, int selEnd) {
            // A stale answer: Java has reported edits since, which Rust will apply and answer.
            if (forSession != session || forSeq != seq || depth != 0) return;
            Editable editable = getText();
            boolean textChanged = !text.contentEquals(editable);
            int length = text.length();
            selStart = Math.max(0, Math.min(selStart, length));
            selEnd = Math.max(0, Math.min(selEnd, length));
            depth++;
            try {
                if (!mirrored) {
                    mirrored = true;
                    marked = false;
                    // Now that the keyboard can see the text. Some keyboards (Samsung) only
                    // predict with these set; on an always-empty proxy they would capitalize
                    // every word.
                    if (plainText) {
                        setInputType(getInputType() | InputType.TYPE_TEXT_FLAG_AUTO_CORRECT
                                | InputType.TYPE_TEXT_FLAG_CAP_SENTENCES);
                    }
                }
                BaseInputConnection.removeComposingSpans(editable);
                if (textChanged) editable.replace(0, editable.length(), text);
                Selection.setSelection(editable, selStart, selEnd);
            } finally {
                depth--;
            }
            lastText = text;
            lastSelStart = selStart;
            lastSelEnd = selEnd;
            lastCompStart = lastCompEnd = -1;
            if (textChanged) {
                // The keyboard's cached view of the text (and any composition) is now wrong.
                ((InputMethodManager) getSystemService(INPUT_METHOD_SERVICE)).restartInput(this);
            }
        }

        private void forwardAndClear() {
            Editable text = getText();
            boolean composing = BaseInputConnection.getComposingSpanStart(text) >= 0;
            if (composing || marked || text.length() > 0) {
                nativeIme(session, composing ? 0 : 1, text.toString(),
                        Math.max(0, Selection.getSelectionStart(text)),
                        Math.max(0, Selection.getSelectionEnd(text)));
                marked = composing;
                if (!composing) {
                    depth++;
                    text.clear();
                    depth--;
                }
            }
        }

        private void endEdit() {
            if (--depth != 0) return;
            if (!mirrored) {
                forwardAndClear();
                return;
            }
            Editable editable = getText();
            String text = editable.toString();
            int selStart = Math.max(0, Selection.getSelectionStart(editable));
            int selEnd = Math.max(0, Selection.getSelectionEnd(editable));
            int compStart = BaseInputConnection.getComposingSpanStart(editable);
            int compEnd = BaseInputConnection.getComposingSpanEnd(editable);
            if (compStart > compEnd) { int swap = compStart; compStart = compEnd; compEnd = swap; }
            if (compStart < 0 || compStart == compEnd) compStart = compEnd = -1;
            if (text.equals(lastText) && selStart == lastSelStart && selEnd == lastSelEnd
                    && compStart == lastCompStart && compEnd == lastCompEnd) {
                return;
            }
            String base = lastText;
            seq++;
            lastText = text;
            lastSelStart = selStart;
            lastSelEnd = selEnd;
            lastCompStart = compStart;
            lastCompEnd = compEnd;
            nativeImeSync(session, seq, base, text, selStart, selEnd, compStart, compEnd);
        }

        @Override public boolean onKeyPreIme(int code, KeyEvent event) {
            if (code == KeyEvent.KEYCODE_BACK && event.getAction() == KeyEvent.ACTION_UP) {
                nativeIme(session, 5, "", 0, 0);
            }
            return super.onKeyPreIme(code, event);
        }

        @Override public InputConnection onCreateInputConnection(EditorInfo info) {
            InputConnection connection = super.onCreateInputConnection(info);
            if (connection == null) return null;
            final long connectionSession = session;
            return new InputConnectionWrapper(connection, false) {
                @Override public boolean beginBatchEdit() {
                    if (connectionSession != session) return false;
                    depth++;
                    return super.beginBatchEdit();
                }
                @Override public boolean endBatchEdit() {
                    if (connectionSession != session) return false;
                    boolean result = super.endBatchEdit();
                    if (depth > 0) endEdit();
                    return result;
                }
                @Override public boolean setComposingText(CharSequence text, int cursor) {
                    if (connectionSession != session) return false;
                    depth++;
                    try { return super.setComposingText(text, cursor); }
                    finally { endEdit(); }
                }
                @Override public boolean setComposingRegion(int start, int end) {
                    if (connectionSession != session) return false;
                    depth++;
                    try { return super.setComposingRegion(start, end); }
                    finally { endEdit(); }
                }
                @Override public boolean finishComposingText() {
                    if (connectionSession != session) return false;
                    depth++;
                    try { return super.finishComposingText(); }
                    finally { endEdit(); }
                }
                @Override public boolean commitText(CharSequence text, int cursor) {
                    if (connectionSession != session) return false;
                    depth++;
                    try { return super.commitText(text, cursor); }
                    finally { endEdit(); }
                }
                @Override public boolean setSelection(int start, int end) {
                    if (connectionSession != session) return false;
                    depth++;
                    try { return super.setSelection(start, end); }
                    finally { endEdit(); }
                }
                @Override public boolean deleteSurroundingText(int before, int after) {
                    if (connectionSession != session) return false;
                    if (forwardDelete(2, before, after)) return true;
                    depth++;
                    try { return super.deleteSurroundingText(before, after); }
                    finally { endEdit(); }
                }
                @Override public boolean deleteSurroundingTextInCodePoints(int before, int after) {
                    if (connectionSession != session) return false;
                    if (forwardDelete(3, before, after)) return true;
                    depth++;
                    try { return super.deleteSurroundingTextInCodePoints(before, after); }
                    finally { endEdit(); }
                }
                @Override public boolean sendKeyEvent(KeyEvent event) {
                    if (connectionSession != session) return false;
                    if (event.getKeyCode() == KeyEvent.KEYCODE_DEL) {
                        if (event.getAction() == KeyEvent.ACTION_DOWN) {
                            Editable text = getText();
                            if (Selection.getSelectionStart(text) != Selection.getSelectionEnd(text)) {
                                commitText("", 1);
                            } else {
                                deleteSurroundingTextInCodePoints(1, 0);
                            }
                        }
                        return true;
                    }
                    if (event.getKeyCode() == KeyEvent.KEYCODE_ENTER) {
                        if (event.getAction() == KeyEvent.ACTION_DOWN) commitText("\n", 1);
                        return true;
                    }
                    // LOCAL PATCH: number/phone keyboards (e.g. Gboard with
                    // TYPE_CLASS_NUMBER) send digits as key events, not commitText. Falling through
                    // to super would edit the proxy outside a batch; commit them like typed text.
                    int unicode = event.getUnicodeChar();
                    if (unicode != 0 && !Character.isISOControl(unicode)) {
                        if (event.getAction() == KeyEvent.ACTION_DOWN) {
                            commitText(new String(Character.toChars(unicode)), 1);
                        }
                        return true;
                    }
                    return super.sendKeyEvent(event);
                }
                @Override public boolean performEditorAction(int action) {
                    if (connectionSession != session) return false;
                    if (action == EditorInfo.IME_ACTION_DONE) {
                        finishComposingText();
                        nativeIme(session, 4, "", 0, 0);
                        return true;
                    }
                    return commitText("\n", 1);
                }
            };
        }
    }

    private static native void nativeIme(long session, int kind, String text, int start, int end);

    private static native void nativeImeSync(long session, int seq, String base, String text,
            int selStart, int selEnd, int compStart, int compEnd);
}
