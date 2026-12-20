package com.termux.terminal;

/** Only the cursor hooks used by the VT parser. SSH owns the session lifecycle. */
public interface TerminalSessionClient {
    Integer getTerminalCursorStyle();
    void onTerminalCursorStateChange(boolean visible);
}
