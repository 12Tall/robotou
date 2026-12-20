package com.termux.terminal;

/** VT diagnostics may include remote terminal data. Keep them out of logcat. */
final class Logger {
    private Logger() {}
    static void logWarn(TerminalSessionClient client, String tag, String message) {}
    static void logError(TerminalSessionClient client, String tag, String message) {}
    static void logStackTraceWithMessage(TerminalSessionClient client, String tag,
                                        String message, Throwable cause) {}
}
