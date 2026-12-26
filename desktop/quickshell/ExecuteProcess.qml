import QtQuick
import Quickshell.Io

// Reusable Quickshell process wrapper for invoking Execute `.program` files
// directly via argv (never through a shell wrapper). Delivers typed output,
// line streaming, bounded buffering, structured `execute.error/1` parsing,
// optional warm `--daemon` forwarding, and safe cancellation/destruction.
Item {
    id: root

    // Invocation configuration.
    property string program: ""
    property string executable: "execute"
    property string manifestDir: ""
    property var inputs: ({})
    property var args: []
    property int timeoutMs: 0
    property bool jsonOutput: false
    property bool jsonErrors: true
    property bool useDaemon: false
    property int maxOutputBytes: 1048576

    // Live execution state and captured outputs.
    property bool running: false
    property int exitCode: -1
    property string stdout: ""
    property string stderr: ""
    property var result: null
    property var error: null
    property bool outputTruncated: false
    property bool stderrTruncated: false

    // Internal lifecycle bookkeeping.
    property int activeRunId: 0
    property int stdoutBytes: 0
    property int stderrBytes: 0
    property string lastStderrLine: ""
    property bool cancelled: false
    property bool timedOut: false
    property bool tornDown: false

    // Typed completion, failure, and streaming signals.
    signal finished(int exitCode, var result, string stderr)
    signal failed(string code, string message)
    signal lineReceived(string line)

    Component.onDestruction: root.teardown()

    Process {
        id: proc
        running: false

        stdout: SplitParser {
            splitMarker: "\n"
            onRead: (line) => root.handleStdoutLine(line)
        }

        stderr: SplitParser {
            splitMarker: "\n"
            onRead: (line) => root.handleStderrLine(line)
        }

        onExited: (code, exitStatus) => root.handleExited(code, exitStatus)
    }

    Timer {
        id: watchdogTimer
        interval: Math.max(1, root.timeoutMs)
        repeat: false
        property int runId: 0
        onTriggered: {
            if (runId !== root.activeRunId)
                return;
            root.handleTimeout();
        }
    }

    function effectiveMaxOutputBytes(): int {
        if (!Number.isInteger(maxOutputBytes) || maxOutputBytes < 1)
            return 1048576;
        return maxOutputBytes;
    }

    function utf8ByteLength(text): int {
        if (typeof text !== "string")
            return 0;
        let bytes = 0;
        for (let i = 0; i < text.length; i++) {
            const code = text.charCodeAt(i);
            if (code < 0x80) {
                bytes += 1;
            } else if (code < 0x800) {
                bytes += 2;
            } else if (code >= 0xD800 && code <= 0xDBFF && i + 1 < text.length) {
                const next = text.charCodeAt(i + 1);
                if (next >= 0xDC00 && next <= 0xDFFF) {
                    bytes += 4;
                    i += 1;
                } else {
                    bytes += 3;
                }
            } else {
                bytes += 3;
            }
        }
        return bytes;
    }

    function isValidInputKey(key): bool {
        return typeof key === "string"
            && key.length > 0
            && key.length <= 128
            && /^[A-Za-z_][A-Za-z0-9_.-]*$/.test(key);
    }

    function containsForbiddenControlChars(value): bool {
        if (typeof value !== "string")
            return true;
        return /[\x00\r\n]/.test(value);
    }

    function isSafeCliToken(value): bool {
        return typeof value === "string"
            && value.length > 0
            && !value.startsWith("-")
            && !/[\x00-\x1f]/.test(value);
    }

    function validateConfiguration() {
        if (!isSafeCliToken(executable)) {
            return {
                code: "invalid_executable",
                message: "executable must be a non-empty name or path without control characters or leading '-'"
            };
        }
        if (!isSafeCliToken(program)) {
            return {
                code: "invalid_program",
                message: "program must be a non-empty path without control characters or leading '-'"
            };
        }
        if (manifestDir.length > 0 && !isSafeCliToken(manifestDir)) {
            return {
                code: "invalid_manifest_dir",
                message: "manifestDir must not contain control characters or start with '-'"
            };
        }
        if (!Number.isInteger(timeoutMs) || timeoutMs < 0) {
            return {
                code: "invalid_timeout",
                message: "timeoutMs must be a non-negative integer"
            };
        }
        if (!Number.isInteger(maxOutputBytes) || maxOutputBytes < 1) {
            return {
                code: "invalid_max_output_bytes",
                message: "maxOutputBytes must be a positive integer"
            };
        }
        if (inputs !== null && inputs !== undefined) {
            if (Array.isArray(inputs) || typeof inputs !== "object") {
                return {
                    code: "invalid_inputs",
                    message: "inputs must be a key/value object"
                };
            }
            const keys = Object.keys(inputs);
            for (let i = 0; i < keys.length; i++) {
                const key = keys[i];
                if (!isValidInputKey(key)) {
                    return {
                        code: "invalid_input_key",
                        message: "invalid input key: " + key
                    };
                }
                const rawValue = inputs[key];
                if (typeof rawValue === "string") {
                    if (containsForbiddenControlChars(rawValue)) {
                        return {
                            code: "invalid_input_value",
                            message: "input value contains forbidden NUL or newline characters for key: " + key
                        };
                    }
                } else if (typeof rawValue === "number") {
                    if (!isFinite(rawValue)) {
                        return {
                            code: "invalid_input_value",
                            message: "input number must be finite for key: " + key
                        };
                    }
                } else if (typeof rawValue !== "boolean") {
                    return {
                        code: "invalid_input_value",
                        message: "input value must be a string, finite number, or boolean for key: " + key
                    };
                }
            }
        }
        if (args !== null && args !== undefined) {
            if (!Array.isArray(args)) {
                return {
                    code: "invalid_args",
                    message: "args must be an array of strings"
                };
            }
            for (let j = 0; j < args.length; j++) {
                const arg = args[j];
                if (typeof arg !== "string" || containsForbiddenControlChars(arg)) {
                    return {
                        code: "invalid_args",
                        message: "each args entry must be a string without NUL or newline characters"
                    };
                }
            }
        }
        return null;
    }

    function buildCommand() {
        const argv = [executable, "run"];
        if (useDaemon)
            argv.push("--daemon");
        if (jsonErrors)
            argv.push("--json-errors");
        if (manifestDir.length > 0) {
            argv.push("--manifest-dir");
            argv.push(manifestDir);
        }
        if (timeoutMs > 0) {
            argv.push("--total-timeout-ms");
            argv.push(String(Math.floor(timeoutMs)));
        }
        argv.push(program);

        const inputMap = (inputs !== null && inputs !== undefined) ? inputs : ({});
        const keys = Object.keys(inputMap).sort();
        for (let i = 0; i < keys.length; i++) {
            const key = keys[i];
            argv.push("--input");
            argv.push(key + "=" + String(inputMap[key]));
        }

        const extraArgs = Array.isArray(args) ? args : [];
        if (extraArgs.length > 0) {
            argv.push("--");
            for (let j = 0; j < extraArgs.length; j++) {
                argv.push(extraArgs[j]);
            }
        }
        return argv;
    }

    function appendBounded(current, currentBytes, line, limitBytes) {
        const prefix = current.length > 0 ? "\n" : "";
        const addition = prefix + line;
        const addBytes = utf8ByteLength(addition);
        if (currentBytes + addBytes <= limitBytes) {
            return {
                text: current + addition,
                bytes: currentBytes + addBytes,
                truncated: false
            };
        }
        return {
            text: current,
            bytes: currentBytes,
            truncated: true
        };
    }

    function parseStructuredError(candidateLine) {
        if (typeof candidateLine !== "string" || candidateLine.length === 0)
            return null;
        try {
            const parsed = JSON.parse(candidateLine);
            if (parsed !== null
                    && !Array.isArray(parsed)
                    && typeof parsed === "object"
                    && parsed.protocol === "execute.error/1"
                    && typeof parsed.code === "string"
                    && typeof parsed.message === "string") {
                return parsed;
            }
        } catch (parseErr) {
            return null;
        }
        return null;
    }

    function reset() {
        stdout = "";
        stderr = "";
        stdoutBytes = 0;
        stderrBytes = 0;
        lastStderrLine = "";
        result = null;
        error = null;
        exitCode = -1;
        outputTruncated = false;
        stderrTruncated = false;
        cancelled = false;
        timedOut = false;
    }

    function start(): bool {
        if (tornDown) {
            failed("process_torn_down", "ExecuteProcess component has been torn down");
            return false;
        }
        if (running || proc.running) {
            failed("already_running", "ExecuteProcess is already running");
            return false;
        }
        const validationError = validateConfiguration();
        if (validationError !== null) {
            reset();
            error = validationError;
            failed(validationError.code, validationError.message);
            return false;
        }

        const argv = buildCommand();
        reset();
        activeRunId += 1;
        running = true;
        proc.command = argv;

        if (timeoutMs > 0) {
            watchdogTimer.runId = activeRunId;
            watchdogTimer.interval = Math.max(1, Math.floor(timeoutMs));
            watchdogTimer.restart();
        }

        proc.running = true;
        return true;
    }

    function cancel() {
        if (!running && !proc.running)
            return;
        cancelled = true;
        activeRunId += 1;
        watchdogTimer.stop();
        running = false;
        if (proc.running)
            proc.running = false;
        error = {
            code: "cancelled",
            message: "ExecuteProcess run was cancelled"
        };
        if (!tornDown)
            failed(error.code, error.message);
    }

    function stop() {
        cancel();
    }

    function teardown() {
        if (tornDown)
            return;
        tornDown = true;
        activeRunId += 1;
        watchdogTimer.stop();
        cancelled = true;
        running = false;
        if (proc.running)
            proc.running = false;
        stdout = "";
        stderr = "";
        stdoutBytes = 0;
        stderrBytes = 0;
        lastStderrLine = "";
        result = null;
    }

    function handleStdoutLine(line) {
        if (tornDown || !running || cancelled || timedOut)
            return;
        const limit = effectiveMaxOutputBytes();
        const updated = appendBounded(stdout, stdoutBytes, String(line), limit);
        if (updated.truncated) {
            outputTruncated = true;
            return;
        }
        stdout = updated.text;
        stdoutBytes = updated.bytes;
        lineReceived(String(line));
    }

    function handleStderrLine(line) {
        if (tornDown || !running || cancelled || timedOut)
            return;
        const textLine = String(line);
        const limit = effectiveMaxOutputBytes();
        if (textLine.trim().length > 0 && utf8ByteLength(textLine) <= limit) {
            lastStderrLine = textLine;
        }
        const updated = appendBounded(stderr, stderrBytes, textLine, limit);
        if (updated.truncated) {
            stderrTruncated = true;
            return;
        }
        stderr = updated.text;
        stderrBytes = updated.bytes;
    }

    function handleTimeout() {
        if (tornDown || !running || cancelled || timedOut)
            return;
        timedOut = true;
        activeRunId += 1;
        watchdogTimer.stop();
        running = false;
        if (proc.running)
            proc.running = false;
        error = {
            code: "timeout",
            message: "ExecuteProcess timed out after " + timeoutMs + " ms"
        };
        result = null;
        failed(error.code, error.message);
    }

    function handleExited(code, exitStatus) {
        if (tornDown || !running || cancelled || timedOut)
            return;
        watchdogTimer.stop();
        running = false;
        exitCode = code;

        if (code === 0) {
            if (outputTruncated) {
                error = {
                    code: "output_truncated",
                    message: "stdout exceeded maxOutputBytes limit (" + effectiveMaxOutputBytes() + ")"
                };
                result = null;
                failed(error.code, error.message);
                finished(code, null, stderr);
                return;
            }
            if (jsonOutput) {
                try {
                    const parsed = JSON.parse(stdout);
                    result = parsed;
                    error = null;
                    finished(code, result, stderr);
                } catch (parseErr) {
                    error = {
                        code: "invalid_json",
                        message: "failed to parse stdout as JSON: " + String(parseErr)
                    };
                    result = null;
                    failed(error.code, error.message);
                    finished(code, null, stderr);
                }
                return;
            }
            result = stdout;
            error = null;
            finished(code, result, stderr);
            return;
        }

        const structured = jsonErrors ? parseStructuredError(lastStderrLine) : null;
        if (structured !== null) {
            error = structured;
        } else {
            error = {
                code: "process_failed",
                message: "execute exited with code " + code,
                exit_code: code
            };
        }
        result = null;
        failed(error.code, error.message);
        finished(code, null, stderr);
    }
}
