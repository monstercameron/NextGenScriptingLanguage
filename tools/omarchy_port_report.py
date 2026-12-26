#!/usr/bin/env python3
"""Classify Omarchy Bash commands by the Execute features they need.

The lexer follows Bash tokenization closely enough for port planning: single,
double and ANSI quotes; backslash escapes; `$(...)`, backticks and `${...}`
nesting; here-documents with their bodies; process substitution; `((...))`;
array assignments; and `[[ ... ]]` conditions. A light parser then attributes
features to commands. It is not a complete Bash parser: `case` patterns inside a
`$(...)` with unbalanced parentheses are approximated. Scripts with a non-shell
shebang (for example Python) are not lexed; they are reported as out of scope.
Functions defined in a script are not reported as external commands. Standard
library only.

Inputs:
  --inventory  the pinned inventory (docs/omarchy-inventory.json)
  --fixtures   directory of upstream scripts (default: the v4.0.4 fixture bin/)
  --checkout   optional local Omarchy checkout; its bin/ scripts are analyzed too
  --manifests  Execute manifest directory, used to mark commands that have one

Outputs a JSON report (--json PATH) and a summary table on stdout. The report ranks
internal helpers (omarchy commands that other scripts call) by distinct calling scripts
in `internal_helper_ranking`; the summary table shows the top few.
"""

from __future__ import annotations

import argparse
import bisect
import hashlib
import json
import os
import re
import sys
from dataclasses import dataclass, field

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DEFAULT_INVENTORY = os.path.join(ROOT, "docs", "omarchy-inventory.json")
DEFAULT_FIXTURES = os.path.join(ROOT, "tests", "fixtures", "omarchy-v4.0.4", "bin")
DEFAULT_MANIFESTS = os.path.join(ROOT, "manifests")
DEFAULT_HELPERS = os.path.join(ROOT, "examples", "omarchy-rewrites", "helpers")
TOP_HELPERS = 12  # helpers shown in the summary table; the JSON report ranks them all
TOP_COMMANDS = 50  # external commands in the Markdown table published in the readiness page

# Config dialects accepted by conf.set (and comment presets shared by conf.*).
CONF_DIALECTS = ("generic", "ini", "shell_env", "hyprlang", "lua_local", "limine", "pam")

# Probe kinds supported by the in-process wait.until applet.
WAIT_UNTIL_PROBES = (
    "file_exists",
    "file_readable",
    "file_changed",
    "socket_exists",
    "tcp_port_open",
    "process_exited",
)

# Native in-process Execute applets recognized for port planning. Each entry names its
# category and the external shell/system commands it can replace.
NATIVE_APPLETS: dict[str, dict] = {
    "unix.request": {"category": "ipc", "replaces": ["nc", "socat"]},
    "hypr.request": {"category": "hyprland", "replaces": ["hyprctl"]},
    "hypr.events": {"category": "hyprland", "replaces": ["hyprctl", "socat"]},
    "sys.facts": {"category": "system", "replaces": ["dmidecode", "lscpu", "uname"]},
    "sys.pci": {"category": "system", "replaces": ["lspci"]},
    "sys.gpus": {"category": "system", "replaces": ["lspci"]},
    "sys.input_devices": {"category": "system", "replaces": ["libinput"]},
    "sys.match": {"category": "system", "replaces": ["dmidecode", "lscpu", "lspci", "uname"]},
    "system.restart_required": {"category": "system", "replaces": ["needrestart"]},
    "lock.try": {"category": "locking", "replaces": ["flock"]},
    "lock.acquire": {"category": "locking", "replaces": ["flock"]},
    "lock.held": {"category": "locking", "replaces": ["flock"]},
    "lock.release": {"category": "locking", "replaces": ["flock"]},
    "desktop.entry_get": {"category": "desktop", "replaces": []},
    "desktop.entry_set": {"category": "desktop", "replaces": []},
    "desktop.exec_argv": {"category": "desktop", "replaces": []},
    "desktop.entry_read": {"category": "desktop", "replaces": []},
    "desktop.entry_write": {"category": "desktop", "replaces": []},
    "desktop.default_for": {"category": "desktop", "replaces": ["xdg-mime", "xdg-settings"]},
    "desktop.set_default": {"category": "desktop", "replaces": ["xdg-mime", "xdg-settings"]},
    "pkg.ensure": {"category": "packages", "replaces": ["pacman", "paru", "yay"]},
    "pkg.list": {"category": "packages", "replaces": ["pacman"]},
    "pkg.owner": {"category": "packages", "replaces": ["pacman"]},
    "pkg.info": {"category": "packages", "replaces": ["pacman"]},
    "pkg.upgrade_plan": {"category": "packages", "replaces": ["checkupdates", "pacman"]},
    "pkg.set_load": {"category": "packages", "replaces": []},
    "pkg.sync_set": {"category": "packages", "replaces": ["pacman"]},
    "proc.find": {"category": "process", "replaces": ["pgrep", "pidof", "ps"]},
    "proc.identity": {"category": "process", "replaces": ["ps"]},
    "proc.signal": {"category": "process", "replaces": ["killall", "pkill"]},
    "proc.wait_exit": {"category": "process", "replaces": ["sleep"]},
    "state.flag_set": {"category": "state", "replaces": ["touch"]},
    "state.flag_clear": {"category": "state", "replaces": ["rm"]},
    "state.flag_is_set": {"category": "state", "replaces": []},
    "state.flag_list": {"category": "state", "replaces": ["find", "ls"]},
    "state.toggle": {"category": "state", "replaces": []},
    "state.value_load": {"category": "state", "replaces": ["cat"]},
    "state.value_store": {"category": "state", "replaces": []},
    "state.delete": {"category": "state", "replaces": ["rm"]},
    "state.debounce": {"category": "state", "replaces": []},
    "fs.list": {"category": "filesystem", "replaces": ["ls"]},
    "fs.find": {"category": "filesystem", "replaces": ["find"]},
    "fs.free_space": {"category": "filesystem", "replaces": ["df"]},
    "fs.remove": {"category": "filesystem", "replaces": ["rm"]},
    "fs.chmod": {"category": "filesystem", "replaces": ["chmod"]},
    "fs.chown": {"category": "filesystem", "replaces": ["chown"]},
    "fs.swap": {"category": "filesystem", "replaces": ["mv"]},
    "fs.touch": {"category": "filesystem", "replaces": ["touch"]},
    "fs.mkdir": {"category": "filesystem", "replaces": ["mkdir"]},
    "fs.read": {"category": "filesystem", "replaces": ["cat"]},
    "fs.stat": {"category": "filesystem", "replaces": ["stat"]},
    "fs.copy": {"category": "filesystem", "replaces": ["cp"]},
    "fs.move": {"category": "filesystem", "replaces": ["mv"]},
    "fs.realpath": {"category": "filesystem", "replaces": ["readlink", "realpath"]},
    "fs.test": {"category": "filesystem", "replaces": []},
    "fs.glob": {"category": "filesystem", "replaces": ["find"]},
    "fs.snapshot": {"category": "filesystem", "replaces": ["cat", "stat"]},
    "fs.write_atomic": {"category": "filesystem", "replaces": ["tee"]},
    "fs.unlink_checked": {"category": "filesystem", "replaces": ["rm"]},
    "fs.ensure_file": {"category": "filesystem", "replaces": ["tee"]},
    "fs.ensure_line": {"category": "filesystem", "replaces": ["grep", "sed"]},
    "fs.ensure_symlink": {"category": "filesystem", "replaces": ["ln"]},
    "fs.ensure_dir": {"category": "filesystem", "replaces": ["mkdir"]},
    "fs.transaction": {"category": "filesystem", "replaces": []},
    "fs.transaction.recover": {"category": "filesystem", "replaces": []},
    "exec.which": {"category": "exec", "replaces": ["which"]},
    "exec.require": {"category": "exec", "replaces": ["which"]},
    "hash.sha256": {"category": "crypto", "replaces": ["sha256sum"]},
    "hash.sha512": {"category": "crypto", "replaces": ["sha512sum"]},
    "hash.hmac_sha256": {"category": "crypto", "replaces": ["openssl"]},
    "wait.until": {"category": "wait", "replaces": ["sleep"], "probes": list(WAIT_UNTIL_PROBES)},
    "conf.set": {"category": "config", "replaces": ["awk", "sed"], "dialects": list(CONF_DIALECTS)},
    "conf.ensure_block": {"category": "config", "replaces": ["awk", "sed"], "dialects": list(CONF_DIALECTS)},
    "conf.remove_block": {"category": "config", "replaces": ["awk", "sed"], "dialects": list(CONF_DIALECTS)},
    "conf.ensure_line_near": {"category": "config", "replaces": ["awk", "sed"], "dialects": list(CONF_DIALECTS)},
    "conf.remove_matching": {"category": "config", "replaces": ["awk", "sed"], "dialects": list(CONF_DIALECTS)},
    "text.regex_match": {"category": "text", "replaces": ["grep"]},
    "text.regex_find_all": {"category": "text", "replaces": ["grep"]},
    "text.regex_replace": {"category": "text", "replaces": ["sed"]},
    "text.regex_split": {"category": "text", "replaces": ["awk", "cut"]},
    "text.glob_match": {"category": "text", "replaces": []},
    "jsonl.parse": {"category": "data", "replaces": ["jq"]},
    "jsonl.stringify": {"category": "data", "replaces": ["jq"]},
    "tsv.parse": {"category": "data", "replaces": ["awk", "cut"]},
    "tsv.stringify": {"category": "data", "replaces": []},
    "env.load": {"category": "data", "replaces": []},
    "env.stringify": {"category": "data", "replaces": []},
    "systemd.unit_state": {"category": "systemd", "replaces": ["systemctl"]},
    "systemd.ensure": {"category": "systemd", "replaces": ["systemctl"]},
    "systemd.reload": {"category": "systemd", "replaces": ["systemctl"]},
    "systemd.daemon_reload": {"category": "systemd", "replaces": ["systemctl"]},
    "systemd.try_restart": {"category": "systemd", "replaces": ["systemctl"]},
    "systemd.list_failed": {"category": "systemd", "replaces": ["systemctl"]},
    "systemd.reset_failed": {"category": "systemd", "replaces": ["systemctl"]},
    "systemd.list_timers": {"category": "systemd", "replaces": ["systemctl"]},
    "system.install_dropin": {"category": "system", "replaces": ["install", "tee"]},
    "apt.ensure": {"category": "packages", "replaces": ["apt", "apt-get"]},
    "apt.policy": {"category": "packages", "replaces": ["apt-cache"]},
    "apt.autoremove": {"category": "packages", "replaces": ["apt-get"]},
    "dpkg.list": {"category": "packages", "replaces": ["dpkg", "dpkg-query"]},
    "snap.list": {"category": "packages", "replaces": ["snap"]},
    "snap.ensure": {"category": "packages", "replaces": ["snap"]},
    "snap.refresh_plan": {"category": "packages", "replaces": ["snap"]},
    "dbus.call": {"category": "ipc", "replaces": ["busctl", "dbus-send", "gdbus"]},
    "dbus.wait_name": {"category": "ipc", "replaces": ["busctl", "gdbus"]},
    "log.emit": {"category": "logging", "replaces": ["logger", "systemd-cat"]},
    "log.query": {"category": "logging", "replaces": ["journalctl"]},
    "i18n.t": {"category": "i18n", "replaces": ["gettext"]},
    "i18n.number": {"category": "i18n", "replaces": []},
    "omarchy.shell.summon": {"category": "omarchy", "replaces": ["omarchy-shell"]},
    "omarchy.shell.call": {"category": "omarchy", "replaces": ["omarchy-shell"]},
    "omarchy.shell.pick_image": {"category": "omarchy", "replaces": ["omarchy-shell"]},
    "gsettings.get": {"category": "gnome", "replaces": ["gsettings"]},
    "gsettings.set": {"category": "gnome", "replaces": ["gsettings"]},
    "gsettings.list": {"category": "gnome", "replaces": ["gsettings"]},
    "gsettings.reset": {"category": "gnome", "replaces": ["gsettings"]},
    "dconf.dump": {"category": "gnome", "replaces": ["dconf"]},
    "dconf.load": {"category": "gnome", "replaces": ["dconf"]},
    "gnome.extensions": {"category": "gnome", "replaces": ["gnome-extensions"]},
    "lua.literal": {"category": "lua", "replaces": []},
    "lua.call_file": {"category": "lua", "replaces": []},
    "lua.read_simple": {"category": "lua", "replaces": []},
    "lua.decode": {"category": "lua", "replaces": []},
    "lua.encode": {"category": "lua", "replaces": []},
    "sudo.authorize": {"category": "sudo", "replaces": ["sudo"]},
    "sudo.revoke": {"category": "sudo", "replaces": ["sudo"]},
    "sudo.status": {"category": "sudo", "replaces": ["sudo"]},
    "sudo.withhold": {"category": "sudo", "replaces": ["sudo"]},
}

_RUN_APPLET_RE = re.compile(r"^\s*(?:if\s+)?run\s+([a-z][a-z0-9_]*\.[a-z][a-z0-9_.]*)\b")
_RUN_EXTERNAL_RE = re.compile(r'^\s*(?:if\s+)?run\s+"([^"]+)"')

# Feature -> (category, what Execute offers instead). "unsupported" blocks a direct
# port, "partial" needs an applet or a rewrite, "supported" maps onto language forms.
FEATURES = {
    "heredoc": ("partial", "a quoted body maps to a triple-quoted raw block with use value, then the command; an expanding body needs its values as bindings"),
    "process_substitution": ("unsupported", "no process substitution; use separate programs"),
    "trap": ("partial", "on exit and on interrupt cover EXIT and INT cleanup; other signals have no equivalent"),
    "eval": ("unsupported", "no string evaluation; write the command as a program"),
    "source": ("partial", "run program file runs another file in process with explicit inputs; shared variables do not cross, and KEY=VALUE env files load with env.load"),
    "exec_builtin": ("partial", "exec replaces the shell; a final exec ports to hand over to, which must be the last statement"),
    "coproc": ("unsupported", "no coprocesses; use listen or stream forms"),
    "background_job": ("partial", "spawn runs owned named jobs; launch detached starts an unowned process; & has no direct equivalent"),
    "associative_array": ("unsupported", "declare -A has no equivalent"),
    "regex_match": ("partial", "needs a text regex applet; Execute compares text exactly"),
    "read_builtin": ("partial", "needs accept or listen input parsing"),
    "getopts": ("partial", "needs an argument parser; use accept with arguments"),
    "array_assign": ("partial", "needs list values: accept as list of text or a list literal"),
    "array_expansion": ("partial", "needs list values: accept as list of text"),
    "parameter_expansion": ("partial", "needs text applets (default, strip, replace)"),
    "arithmetic": ("partial", "needs number applets"),
    "local_variable": ("partial", "locals are per reusable program, not per shell function"),
    "ansi_quote": ("partial", "needs literal text; ANSI escape rules differ"),
    "command_substitution": ("supported", "capture with as name"),
    "function_definition": ("supported", "reusable programs"),
    "loop": ("supported", "for each, repeat or while"),
    "conditional": ("supported", "if and otherwise"),
    "pipeline": ("supported", "pipe to or then"),
    "redirection": ("supported", "then save, discard stderr or direct argv"),
    "positional_arguments": ("supported", "accept arguments as list of text from arguments"),
    "environment_variable": ("supported", "accept from environment"),
    "privileged_command": ("supported", "declare effects and capabilities in a manifest"),
}

PRIVILEGED = {
    "sudo", "pkexec", "doas", "systemctl", "pacman", "yay", "paru", "apt", "apt-get",
    "dnf", "flatpak", "snap", "mount", "umount", "chown", "chmod",
}
SHELL_BUILTIN_FEATURES = {
    "read": "read_builtin",
    "getopts": "getopts",
    "local": "local_variable",
    "trap": "trap",
    "eval": "eval",
    "source": "source",
    ".": "source",
    "exec": "exec_builtin",
    "coproc": "coproc",
}
NON_EXTERNAL = {
    "declare", "typeset", "printf", "echo", "test", "[", "true", "false", "cd", "set",
    "shift", "export", "unset", "return", "exit", "break", "continue", "wait", "jobs",
    "kill", "pwd", "let", "umask", "alias", "unalias", "readonly", "shopt",
}
# Longest first, so `<<<`, `<<-`, `;;&` and `;&` are not split into shorter operators.
OPERATORS = [
    "&>>", "<<<", "<<-", ";;&", ";;", ";&", "&&", "||", "|&", ">>", "<<", "<&", ">&", "<>", ">|",
    "&>", "|", "&", ";", "(", ")", "<", ">",
]
REDIRECTIONS = {"&>>", "<<<", "<<-", ">>", "<<", "<&", ">&", "<>", ">|", "&>", "<", ">"}
COMMAND_SEPARATORS = {";", ";;", ";&", ";;&", "&&", "||", "|", "|&", "&", "(", ")"}
COMMAND_OPENERS = {"then", "do", "else", "elif", "if", "while", "until", "!", "{", "time"}
NAME = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
FUNC_NAME = re.compile(r"[A-Za-z_][A-Za-z0-9_.:-]*")
ASSIGNMENT = re.compile(r"[A-Za-z_][A-Za-z0-9_]*(\[[^\]]*\])?\+?=")
SHELL_INTERPRETERS = {"bash", "sh", "dash", "ash"}
EXTGLOB_PREFIXES = ("?", "*", "+", "@", "!")


class LexError(Exception):
    def __init__(self, line: int, message: str):
        super().__init__(f"line {line}: {message}")
        self.line = line


@dataclass
class Token:
    kind: str  # WORD, OP, NEWLINE, PROCSUB, ARITH, EOF
    text: str
    line: int
    features: set = field(default_factory=set)
    details: list = field(default_factory=list)


class Lexer:
    def __init__(self, source: str):
        self.s = source
        self.i = 0
        self.tokens: list[Token] = []
        self.pending: list[tuple[Token, str, bool, bool]] = []
        self._newlines = [i for i, c in enumerate(source) if c == "\n"]

    def _line(self, pos: int) -> int:
        """One-based line of a character position, independent of scan order."""
        return bisect.bisect_left(self._newlines, pos) + 1

    def run(self) -> list[Token]:
        while True:
            self._skip_blanks()
            if self.i >= len(self.s):
                break
            c = self.s[self.i]
            if c == "\n":
                self._newline()
                continue
            if c == "#":
                self._comment()
                continue
            if c in "<>" and self.s.startswith("(", self.i + 1):
                self._procsub()
                continue
            if self.s.startswith("((", self.i) and self._command_start():
                start = self.i
                end = self._balanced(self.i, "(", ")")
                tok = Token("ARITH", self.s[start:end], self._line(start))
                tok.features.add("arithmetic")
                self.tokens.append(tok)
                self.i = end
                continue
            op = self._match_operator()
            if op:
                self.tokens.append(Token("OP", op, self._line(self.i)))
                self.i += len(op)
                continue
            self._word()
        self.tokens.append(Token("EOF", "", self._line(len(self.s))))
        for tok, delimiter, _strip, quoted in self.pending:
            tok.details.append({"heredoc": delimiter, "quoted": quoted, "body_lines": 0, "unterminated": True})
        self.pending = []
        return self.tokens

    def _command_start(self) -> bool:
        """True where a command or an arithmetic command may begin."""
        if not self.tokens:
            return True
        last = self.tokens[-1]
        if last.kind in ("NEWLINE", "EOF"):
            return True
        if last.kind == "OP" and last.text in COMMAND_SEPARATORS:
            return True
        # `if ((...))`, `while ((...))` and `then ((...))` open an arithmetic command.
        return last.kind == "WORD" and last.text in ("if", "elif", "while", "until", "then", "do", "else")

    def _skip_blanks(self) -> None:
        while self.i < len(self.s):
            c = self.s[self.i]
            if c in " \t":
                self.i += 1
            elif c == "\\" and self.s.startswith("\n", self.i + 1):
                self.i += 2
            else:
                break

    def _comment(self) -> None:
        end = self.s.find("\n", self.i)
        self.i = len(self.s) if end < 0 else end

    def _match_operator(self) -> str | None:
        for op in OPERATORS:
            if self.s.startswith(op, self.i):
                return op
        return None

    def _newline(self) -> None:
        self.tokens.append(Token("NEWLINE", "\n", self._line(self.i)))
        self.i += 1
        # Here-document bodies start on the line after the operator and end at a
        # line equal to the delimiter (after tab stripping for `<<-`).
        for tok, delimiter, strip_tabs, quoted in self.pending:
            body_lines = 0
            while self.i < len(self.s):
                end = self.s.find("\n", self.i)
                end = len(self.s) if end < 0 else end
                text = self.s[self.i:end]
                self.i = min(end + 1, len(self.s))
                body_lines += 1
                candidate = text.lstrip("\t") if strip_tabs else text
                if candidate == delimiter:
                    break
            tok.details.append({"heredoc": delimiter, "quoted": quoted, "body_lines": body_lines})
        self.pending = []

    def _procsub(self) -> None:
        start = self.i
        end = self._balanced(self.i + 1, "(", ")")
        tok = Token("PROCSUB", self.s[start:end], self._line(start))
        tok.features.add("process_substitution")
        self.tokens.append(tok)
        self.i = end

    def _balanced(self, start: int, open_ch: str, close_ch: str) -> int:
        """Return the index just past the group that opens at or after `start`."""
        i = start
        while i < len(self.s) and self.s[i] != open_ch:
            i += 1
        if i >= len(self.s):
            raise LexError(self._line(start), f"expected {open_ch!r}")
        depth = 0
        while i < len(self.s):
            c = self.s[i]
            if c == "\\":
                i += 2
                continue
            if c == "'":
                end = self.s.find("'", i + 1)
                if end < 0:
                    raise LexError(self._line(i), "unterminated single quote")
                i = end + 1
                continue
            if c == '"':
                i = self._double_end(i)
                continue
            if c == "#" and (i == 0 or self.s[i - 1] in " \t\n;&|()"):
                end = self.s.find("\n", i)
                i = len(self.s) if end < 0 else end
                continue
            if c == open_ch:
                depth += 1
            elif c == close_ch:
                depth -= 1
                if depth == 0:
                    return i + 1
            i += 1
        raise LexError(self._line(start), f"unterminated {open_ch!r} group")

    def _double_end(self, start: int) -> int:
        i = start + 1
        while i < len(self.s):
            c = self.s[i]
            if c == "\\":
                i += 2
                continue
            if c == '"':
                return i + 1
            if c == "$" and self.s[i + 1:i + 2] == "(":
                i = self._balanced(i + 1, "(", ")")
                continue
            if c == "`":
                i = self._backtick_end(i)
                continue
            i += 1
        raise LexError(self._line(start), "unterminated double quote")

    def _backtick_end(self, start: int) -> int:
        i = start + 1
        while i < len(self.s):
            if self.s[i] == "\\":
                i += 2
                continue
            if self.s[i] == "`":
                return i + 1
            i += 1
        raise LexError(self._line(start), "unterminated backtick")

    def _word(self) -> None:
        start = self.i
        tok = Token("WORD", "", self._line(start))
        chars: list[str] = []
        quoted = False
        while self.i < len(self.s):
            c = self.s[self.i]
            if c in " \t\n;&|()<>":
                break
            if c == "\\":
                if self.s.startswith("\n", self.i + 1):
                    self.i += 2
                    continue
                chars.append(self.s[self.i:self.i + 2])
                self.i += 2
                continue
            if c == "'":
                end = self.s.find("'", self.i + 1)
                if end < 0:
                    raise LexError(self._line(self.i), "unterminated single quote")
                chars.append(self.s[self.i:end + 1])
                self.i = end + 1
                quoted = True
                continue
            if c == '"':
                end = self._double_end(self.i)
                self._scan_dollars(self.i + 1, end - 1, tok)
                chars.append(self.s[self.i:end])
                self.i = end
                quoted = True
                continue
            if c == "`":
                end = self._backtick_end(self.i)
                tok.features.add("command_substitution")
                chars.append(self.s[self.i:end])
                self.i = end
                continue
            if c == "$":
                end = self._dollar_end(self.i, tok)
                if self.s[self.i + 1:self.i + 2] in ("'", '"'):
                    quoted = True
                chars.append(self.s[self.i:end])
                self.i = end
                continue
            if c == "=" and self.s.startswith("(", self.i + 1):
                prefix = "".join(chars)
                if ASSIGNMENT.fullmatch(prefix + "=") and not prefix.endswith("="):
                    end = self._balanced(self.i + 1, "(", ")")
                    tok.features.add("array_assign")
                    chars.append(self.s[self.i:end])
                    self.i = end
                    break
            chars.append(c)
            self.i += 1
        if self.i == start:
            # Defensive: never loop on a character the word rules do not consume.
            chars = [self.s[start]]
            self.i = start + 1
        tok.text = "".join(chars)
        prev = self.tokens[-1] if self.tokens else None
        if prev is not None and prev.kind == "OP" and prev.text in ("<<", "<<-"):
            delimiter = re.sub(r"[\"'\\]", "", tok.text)
            self.pending.append((tok, delimiter, prev.text == "<<-", quoted or "\\" in tok.text))
            tok.features.add("heredoc")
        self.tokens.append(tok)

    def _scan_dollars(self, start: int, stop: int, tok: Token) -> None:
        """Record expansions inside a double-quoted segment without changing its text."""
        i = start
        while i < stop:
            if self.s[i] == "$":
                i = min(self._dollar_end(i, tok), stop)
            else:
                i += 1

    def _dollar_end(self, start: int, tok: Token) -> int:
        """End index of a `$` expansion that begins at `start`."""
        nxt = self.s[start + 1:start + 2]
        if nxt == "(":
            if self.s[start + 2:start + 3] == "(":
                tok.features.add("arithmetic")
            else:
                tok.features.add("command_substitution")
            end = self._balanced(start + 1, "(", ")")
            # The body is shell text too, so its own expansions are features.
            self._scan_dollars(start + 2, end - 1, tok)
            return end
        if nxt == "{":
            tok.features.add("parameter_expansion")
            end = self._balanced(start + 1, "{", "}")
            if re.search(r"\[[@*]\]", self.s[start + 2:end - 1]):
                tok.features.add("array_expansion")
            return end
        if nxt == "'":
            end = start + 2
            while end < len(self.s) and self.s[end] != "'":
                end += 2 if self.s[end] == "\\" else 1
            tok.features.add("ansi_quote")
            return min(end + 1, len(self.s))
        if nxt == '"':
            return self._double_end(start + 1)
        match = NAME.match(self.s, start + 1)
        if match:
            name = match.group(0)
            if re.search(r"[A-Z]", name):
                tok.details.append({"environment": name})
                tok.features.add("environment_variable")
            return match.end()
        if nxt and (nxt.isdigit() or nxt in "@*"):
            tok.features.add("positional_arguments")
            return start + 2
        if nxt == "#":
            tok.features.add("positional_arguments")
            return start + 2
        if nxt:
            return start + 2
        return start + 1


def tokenize(source: str) -> list[Token]:
    return Lexer(source).run()


def analyze_source(source: str) -> dict:
    """Return features, commands and a verdict for one shell script."""
    tokens = tokenize(source)
    features: list[dict] = []

    def note(feature: str, line: int, detail: str = "") -> None:
        features.append({"feature": feature, "line": line, "detail": detail})

    for tok in tokens:
        for feature in sorted(tok.features):
            note(feature, tok.line, tok.text[:60])
        if tok.kind == "OP" and tok.text in REDIRECTIONS:
            note("redirection", tok.line, tok.text)
        if tok.kind == "OP" and tok.text == "&":
            note("background_job", tok.line, "&")
        if tok.kind == "OP" and tok.text == "|":
            note("pipeline", tok.line, "|")

    commands: list[dict] = []
    functions: set[str] = set()
    # One entry per open `case`: (state, pattern_paren_depth)
    # state is "subject" before `in`, "pattern" for labels, "body" for commands.
    case_states: list[tuple[str, int]] = []
    command_start = True
    index = 0
    n = len(tokens)
    while index < n:
        tok = tokens[index]
        if tok.kind in ("NEWLINE", "EOF"):
            command_start = True
            index += 1
            continue
        if tok.kind == "OP":
            if case_states and case_states[-1][0] == "pattern":
                state, depth = case_states[-1]
                if tok.text == "(":
                    prev = tokens[index - 1] if index > 0 else None
                    if prev is not None and prev.kind == "WORD" and prev.text.endswith(EXTGLOB_PREFIXES):
                        case_states[-1] = (state, depth + 1)
                elif tok.text == ")":
                    if depth > 0:
                        case_states[-1] = (state, depth - 1)
                    else:
                        case_states[-1] = ("body", 0)
            elif case_states and case_states[-1][0] == "body" and tok.text in (";;", ";&", ";;&"):
                case_states[-1] = ("pattern", 0)
            command_start = tok.text in COMMAND_SEPARATORS
            index += 1
            continue
        if tok.kind in ("PROCSUB", "ARITH"):
            command_start = False
            index += 1
            continue
        word = tok.text
        if case_states and case_states[-1][0] == "subject" and word == "in":
            case_states[-1] = ("pattern", 0)
            command_start = True
            index += 1
            continue
        if case_states and case_states[-1][0] == "pattern" and command_start and word != "esac":
            # A case label such as `start|on)`, `@(a|b))`, or `*)` is a pattern, not a command.
            index += 1
            continue
        if command_start and word in ("if", "elif", "while", "until", "case"):
            note("conditional" if word in ("if", "elif", "case") else "loop", tok.line, word)
            if word == "case":
                case_states.append(("subject", 0))
            command_start = word != "case"
            index += 1
            continue
        if command_start and word in ("for", "select"):
            note("loop", tok.line, word)
            command_start = False
            index += 1
            continue
        if command_start and word == "[[":
            note("conditional", tok.line, "[[")
            j = index + 1
            while j < n and tokens[j].kind != "EOF" and not (tokens[j].kind == "WORD" and tokens[j].text == "]]"):
                if tokens[j].kind == "WORD" and tokens[j].text == "=~":
                    note("regex_match", tokens[j].line, "=~")
                j += 1
            index = j + 1
            command_start = False
            continue
        if command_start and word == "function":
            note("function_definition", tok.line, "function keyword")
            index += 1
            if index < n and tokens[index].kind == "WORD" and FUNC_NAME.fullmatch(tokens[index].text):
                functions.add(tokens[index].text)
                index += 1
                if (
                    index + 1 < n
                    and tokens[index].kind == "OP"
                    and tokens[index].text == "("
                    and tokens[index + 1].kind == "OP"
                    and tokens[index + 1].text == ")"
                ):
                    index += 2
                command_start = True
            else:
                command_start = False
            continue
        if command_start and word in COMMAND_OPENERS:
            command_start = True
            index += 1
            continue
        if command_start and word == "exec":
            # `exec CMD ARGS` replaces the shell with CMD, so CMD is the command.
            note("exec_builtin", tok.line, "exec")
            command_start = True
            index += 1
            continue
        if command_start and word in ("esac", "in", "fi", "done", "}"):
            if word == "esac" and case_states:
                case_states.pop()
            command_start = word in ("in", "}")
            index += 1
            continue
        if (
            command_start
            and index + 2 < n
            and tokens[index + 1].kind == "OP"
            and tokens[index + 1].text == "("
            and tokens[index + 2].kind == "OP"
            and tokens[index + 2].text == ")"
            and FUNC_NAME.fullmatch(word)
        ):
            note("function_definition", tok.line, word)
            functions.add(word)
            index += 3
            command_start = True
            continue
        if command_start and ASSIGNMENT.match(word):
            index += 1
            continue
        if command_start and tok.kind == "WORD":
            commands.append({"name": word, "line": tok.line})
            if word in PRIVILEGED:
                note("privileged_command", tok.line, word)
            if word in SHELL_BUILTIN_FEATURES:
                note(SHELL_BUILTIN_FEATURES[word], tok.line, word)
            if word in ("declare", "typeset"):
                j = index + 1
                flags = []
                while j < n and tokens[j].kind == "WORD" and tokens[j].text.startswith("-"):
                    flags.append(tokens[j].text)
                    j += 1
                if any("A" in flag for flag in flags):
                    note("associative_array", tok.line, " ".join(flags))
                if any("a" in flag for flag in flags):
                    note("array_assign", tok.line, "declare -a")
            command_start = False
            index += 1
            continue
        command_start = False
        index += 1

    external = sorted({c["name"] for c in commands
                       if c["name"] not in SHELL_BUILTIN_FEATURES and c["name"] not in NON_EXTERNAL
                       and c["name"] not in functions})
    external_set = set(external)
    call_lines: dict[str, set[int]] = {}
    for c in commands:
        if c["name"] in external_set:
            call_lines.setdefault(c["name"], set()).add(c["line"])
    categories = {"unsupported": 0, "partial": 0, "supported": 0}
    for item in features:
        categories[FEATURES[item["feature"]][0]] += 1
    if categories["unsupported"]:
        verdict = "blocked"
    elif categories["partial"]:
        verdict = "partial"
    else:
        verdict = "portable"
    return {
        "verdict": verdict,
        "counts": categories,
        "features": features,
        "feature_names": sorted({item["feature"] for item in features}),
        "functions": sorted(functions),
        "external_commands": external,
        "external_call_lines": {name: len(lines) for name, lines in call_lines.items()},
    }


def shebang_interpreter(source: str) -> str | None:
    """Return the interpreter named on the first line, or None when there is no shebang."""
    first = source.split("\n", 1)[0].lstrip("\ufeff")
    if not first.startswith("#!"):
        return None
    words = first[2:].split()
    if not words:
        return None
    interpreter = os.path.basename(words[0])
    if interpreter == "env":
        i = 1
        while i < len(words):
            word = words[i]
            if word in ("-u", "-C", "--unset", "--chdir"):
                i += 2
                continue
            if word == "--":
                i += 1
                break
            if word in ("-S", "--split-string"):
                i += 1
                continue
            if word.startswith("-S") and len(word) > 2:
                return os.path.basename(word[2:])
            if word.startswith("-"):
                i += 1
                continue
            if "=" in word and not word.startswith("/"):
                i += 1
                continue
            break
        if i >= len(words):
            return None
        interpreter = os.path.basename(words[i])
    return interpreter


def _normalize_language(interpreter: str) -> str:
    low = interpreter.lower()
    if low.startswith("python"):
        return "python"
    if low.startswith("ruby"):
        return "ruby"
    if low in ("node", "nodejs"):
        return "node"
    if low.startswith("perl"):
        return "perl"
    if low in ("awk", "gawk", "mawk", "nawk"):
        return "awk"
    if low.startswith("lua"):
        return "lua"
    return low


def manifest_binaries(manifest_dir: str) -> set[str]:
    binaries: set[str] = set()
    if not os.path.isdir(manifest_dir):
        return binaries
    for name in os.listdir(manifest_dir):
        if not name.endswith(".json"):
            continue
        try:
            with open(os.path.join(manifest_dir, name), encoding="utf-8") as handle:
                data = json.load(handle)
        except (OSError, ValueError):
            continue
        binary = data.get("binary") if isinstance(data, dict) else None
        if isinstance(binary, str):
            binaries.add(os.path.basename(binary))
    return binaries


def manifest_applets(manifest_dir: str) -> set[str]:
    """Return in-process applet names declared by `@execute-applet` manifests."""
    applets: set[str] = set()
    if not os.path.isdir(manifest_dir):
        return applets
    for name in os.listdir(manifest_dir):
        if not name.endswith(".json"):
            continue
        try:
            with open(os.path.join(manifest_dir, name), encoding="utf-8") as handle:
                data = json.load(handle)
        except (OSError, ValueError):
            continue
        if not isinstance(data, dict):
            continue
        if data.get("binary") == "@execute-applet" and isinstance(data.get("name"), str):
            applets.add(data["name"])
    return applets


def command_to_applets(available_applets: set[str] | None = None) -> dict[str, list[str]]:
    """Map external shell commands to native Execute applets that replace them."""
    mapping: dict[str, set[str]] = {}
    for applet, meta in NATIVE_APPLETS.items():
        if available_applets is not None and applet not in available_applets:
            continue
        for command in meta.get("replaces", []):
            mapping.setdefault(command, set()).add(applet)
    return {cmd: sorted(applets) for cmd, applets in mapping.items()}


def _scan_program_calls(program_path: str) -> tuple[list[str], list[str]]:
    """Extract native applet names and external command spawns from a `.program` file."""
    applets: set[str] = set()
    externals: set[str] = set()
    with open(program_path, encoding="utf-8", errors="replace") as handle:
        for line in handle:
            stripped = line.lstrip()
            if not stripped or stripped.startswith("#"):
                continue
            code = stripped.split("#", 1)[0]
            applet_match = _RUN_APPLET_RE.match(code)
            if applet_match:
                applets.add(applet_match.group(1))
                continue
            ext_match = _RUN_EXTERNAL_RE.match(code)
            if ext_match:
                externals.add(ext_match.group(1))
    return sorted(applets), sorted(externals)


def discover_helper_modules(helpers_dir: str) -> list[dict]:
    """Discover reusable typed `.program` helper modules under `helpers_dir`."""
    if not helpers_dir or not os.path.isdir(helpers_dir):
        return []
    modules: list[dict] = []
    for entry in sorted(os.listdir(helpers_dir)):
        subdir = os.path.join(helpers_dir, entry)
        if not os.path.isdir(subdir):
            continue
        program_path = os.path.join(subdir, "helper.program")
        if not os.path.isfile(program_path):
            candidates = sorted(name for name in os.listdir(subdir) if name.endswith(".program"))
            if not candidates:
                continue
            program_path = os.path.join(subdir, candidates[0])
        cases_path = os.path.join(subdir, "cases.json")
        cases_data: dict = {}
        has_cases = os.path.isfile(cases_path)
        if has_cases:
            try:
                with open(cases_path, encoding="utf-8") as handle:
                    parsed = json.load(handle)
                if isinstance(parsed, dict):
                    cases_data = parsed
            except (OSError, ValueError):
                cases_data = {}
        omarchy_command = cases_data.get("omarchy_command")
        if not isinstance(omarchy_command, str) or not omarchy_command:
            omarchy_command = f"omarchy-{entry}"
        raw_aliases = cases_data.get("aliases", [])
        aliases = [item for item in raw_aliases if isinstance(item, str) and item] if isinstance(raw_aliases, list) else []
        raw_cases = cases_data.get("cases", [])
        case_count = len(raw_cases) if isinstance(raw_cases, list) else 0
        applets, external_spawns = _scan_program_calls(program_path)
        rel_program = os.path.relpath(program_path, ROOT).replace(os.sep, "/")
        rel_cases = os.path.relpath(cases_path, ROOT).replace(os.sep, "/") if has_cases else None
        if rel_program.startswith(".."):
            rel_program = program_path
        if rel_cases and rel_cases.startswith(".."):
            rel_cases = cases_path
        modules.append({
            "name": entry,
            "omarchy_command": omarchy_command,
            "aliases": aliases,
            "program": rel_program,
            "cases": rel_cases,
            "case_count": case_count,
            "applets": applets,
            "external_spawns": external_spawns,
            "uses_shell": bool(external_spawns),
            "zero_bash": not external_spawns,
        })
    return modules


def analyze_file(path: str, expected_sha: str | None, manifests: set[str]) -> dict:
    with open(path, "rb") as handle:
        raw = handle.read()
    digest = hashlib.sha256(raw).hexdigest()
    if raw.startswith(b"\x7fELF"):
        return {
            "sha256": digest,
            "sha256_matches_inventory": (expected_sha == digest) if expected_sha else None,
            "line_endings": "binary",
            "lines": 0,
            "analysis": "binary",
            "language": "elf",
            "verdict": "out_of_scope",
            "counts": {},
            "features": [],
            "feature_names": [],
            "functions": [],
            "external_commands": [],
        }
    decoded = raw.decode("utf-8", errors="replace")
    # Checked-out Windows fixtures carry CRLF. Bash on Linux would see the CR as
    # part of every word, so normalize before lexing and say so in the report.
    crlf = "\r\n" in decoded
    source = decoded.replace("\r\n", "\n")
    result: dict = {
        "sha256": digest,
        "sha256_matches_inventory": (expected_sha == digest) if expected_sha else None,
        "line_endings": "crlf_normalized" if crlf else "lf",
        "lines": source.count("\n") + (0 if source.endswith("\n") or not source else 1),
    }
    interpreter = shebang_interpreter(source)
    if interpreter is not None and interpreter not in SHELL_INTERPRETERS:
        # Not shell: the Bash lexer would read Python/other tokens as commands, so skip it.
        result.update({
            "analysis": "not_shell",
            "language": _normalize_language(interpreter),
            "verdict": "out_of_scope",
            "counts": {},
            "features": [],
            "feature_names": [],
            "functions": [],
            "external_commands": [],
        })
        return result
    try:
        result.update(analyze_source(source))
        result["analysis"] = "lexed"
        result["language"] = "shell"
    except LexError as error:
        result.update({
            "analysis": "lex_error",
            "error": str(error),
            "verdict": "blocked",
            "counts": {},
            "features": [],
            "feature_names": [],
            "external_commands": [],
        })
    call_lines = result.pop("external_call_lines", {})
    result["external_commands"] = [
        {"name": name, "manifest": name in manifests, "call_lines": call_lines.get(name, 0)}
        for name in result.get("external_commands", [])
    ]
    return result


def build_report(args: argparse.Namespace) -> dict:
    with open(args.inventory, encoding="utf-8") as handle:
        inventory = json.load(handle)
    manifests = manifest_binaries(args.manifests)
    available_applets = manifest_applets(args.manifests)
    cmd_applets = command_to_applets(available_applets if available_applets else None)
    helpers_dir = getattr(args, "helpers", DEFAULT_HELPERS)
    helper_modules = discover_helper_modules(helpers_dir)
    helper_by_cmd: dict[str, dict] = {}
    for mod in helper_modules:
        helper_by_cmd[mod["omarchy_command"]] = mod
        for alias in mod.get("aliases", []):
            helper_by_cmd[alias] = mod
    inventory_paths = {entry["path"]: entry for entry in inventory["commands"]}
    scripts: dict[str, dict] = {}

    def add(directory: str, label: str) -> None:
        if not os.path.isdir(directory):
            return
        for name in sorted(os.listdir(directory)):
            full = os.path.join(directory, name)
            if not os.path.isfile(full):
                continue
            key = f"bin/{name}"
            expected = inventory_paths.get(key, {}).get("sha256")
            analyzed = analyze_file(full, expected, manifests)
            analyzed["source"] = label
            analyzed["in_inventory"] = key in inventory_paths
            scripts[key] = analyzed

    add(args.fixtures, "fixture")
    if args.checkout:
        add(os.path.join(args.checkout, "bin"), "checkout")

    rows = []
    for entry in inventory["commands"]:
        path = entry["path"]
        if path in scripts:
            rows.append({"path": path, "status": "analyzed", "verdict": scripts[path]["verdict"]})
        else:
            rows.append({"path": path, "status": "no_source_available", "verdict": None})

    verdicts = {"portable": 0, "partial": 0, "blocked": 0}
    feature_scripts: dict[str, int] = {}
    command_scripts: dict[str, int] = {}
    command_lines: dict[str, int] = {}
    for item in scripts.values():
        verdicts[item["verdict"]] = verdicts.get(item["verdict"], 0) + 1
        for feature in item.get("feature_names", []):
            feature_scripts[feature] = feature_scripts.get(feature, 0) + 1
        for command in item.get("external_commands", []):
            name = command["name"]
            command_scripts[name] = command_scripts.get(name, 0) + 1
            command_lines[name] = command_lines.get(name, 0) + command.get("call_lines", 0)
    # Ranked by how many scripts call each external command: the applet demand order.
    command_ranking = [
        {
            "name": name,
            "scripts": count,
            "call_lines": command_lines[name],
            "manifest": name in manifests,
            "native_applets": cmd_applets.get(name, []),
            "applet_available": bool(cmd_applets.get(name)),
        }
        for name, count in sorted(command_scripts.items(), key=lambda item: (-item[1], item[0]))
    ]

    # Internal helpers are omarchy commands that other scripts call. Ranked by the number
    # of distinct calling scripts (self-calls excluded): the order to port them in.
    helper_names = {path[len("bin/"):] for path in inventory_paths} | {key[len("bin/"):] for key in scripts}
    helper_callers: dict[str, set[str]] = {}
    for path, item in scripts.items():
        for command in item.get("external_commands", []):
            name = command["name"]
            if name in helper_names and path != f"bin/{name}":
                helper_callers.setdefault(name, set()).add(path)
    internal_helper_ranking = [
        {
            "name": name,
            "path": f"bin/{name}",
            "scripts": len(callers),
            "callers": sorted(callers),
            "manifest": name in manifests,
            "helper_module": name in helper_by_cmd,
            "helper_module_path": helper_by_cmd[name]["program"] if name in helper_by_cmd else None,
        }
        for name, callers in sorted(helper_callers.items(), key=lambda item: (-len(item[1]), item[0]))
    ]

    native_catalog = {}
    for applet, meta in sorted(NATIVE_APPLETS.items()):
        entry = {
            "category": meta["category"],
            "in_manifest": applet in available_applets,
            "replaces": list(meta.get("replaces", [])),
        }
        if "dialects" in meta:
            entry["dialects"] = list(meta["dialects"])
        if "probes" in meta:
            entry["probes"] = list(meta["probes"])
        native_catalog[applet] = entry

    ranking_total = len(internal_helper_ranking)
    ranking_ported = sum(1 for item in internal_helper_ranking if item["helper_module"])
    edges_total = sum(item["scripts"] for item in internal_helper_ranking)
    edges_ported = sum(item["scripts"] for item in internal_helper_ranking if item["helper_module"])
    inventory_cmd_names = {path[len("bin/"):] for path in inventory_paths}
    ported_inventory_names = sorted(name for name in helper_by_cmd if name in inventory_cmd_names)

    rel_helpers_dir = os.path.relpath(helpers_dir, ROOT).replace(os.sep, "/") if helpers_dir else None
    if rel_helpers_dir and rel_helpers_dir.startswith(".."):
        rel_helpers_dir = helpers_dir

    metrics = compute_metrics(scripts, verdicts)
    analyzed_inventory = sum(1 for row in rows if row["status"] == "analyzed")
    return {
        "tool": "tools/omarchy_port_report.py",
        "inventory": {
            "release_tag": inventory["release_tag"],
            "commit": inventory["commit"],
            "command_count": inventory["command_count"],
        },
        "method": "Bash-style tokenization with a light command parser; approximate for nested case patterns.",
        "coverage": {
            "inventory_commands": len(inventory["commands"]),
            "analyzed": analyzed_inventory,
            "no_source_available": len(inventory["commands"]) - analyzed_inventory,
            "extra_sources": sum(1 for item in scripts.values() if not item["in_inventory"]),
        },
        "verdicts": verdicts,
        "metrics": metrics,
        "native_applets": {
            "count": len(native_catalog),
            "manifest_count": sum(1 for meta in native_catalog.values() if meta["in_manifest"]),
            "total_manifest_applets": len(available_applets),
            "conf_dialects": list(CONF_DIALECTS),
            "wait_until_probes": list(WAIT_UNTIL_PROBES),
            "catalog": native_catalog,
        },
        "helper_modules": {
            "directory": rel_helpers_dir,
            "count": len(helper_modules),
            "zero_bash_count": sum(1 for mod in helper_modules if mod["zero_bash"]),
            "modules": helper_modules,
        },
        "helper_module_coverage": {
            "helpers_available": len(helper_modules),
            "helpers_zero_bash": sum(1 for mod in helper_modules if mod["zero_bash"]),
            "helpers_with_cases": sum(1 for mod in helper_modules if mod["cases"] is not None),
            "total_cases": sum(mod["case_count"] for mod in helper_modules),
            "ranking_helpers_total": ranking_total,
            "ranking_helpers_ported": ranking_ported,
            "ranking_helpers_ratio": (ranking_ported / ranking_total) if ranking_total else 0.0,
            "ranking_caller_edges_total": edges_total,
            "ranking_caller_edges_ported": edges_ported,
            "inventory_helpers_ported": len(ported_inventory_names),
            "ported_names": sorted(helper_by_cmd.keys()),
        },
        "external_command_ranking": command_ranking,
        "internal_helper_ranking": internal_helper_ranking,
        "feature_scripts": dict(sorted(feature_scripts.items())),
        "feature_categories": {name: FEATURES[name][0] for name in sorted(FEATURES)},
        "scripts": dict(sorted(scripts.items())),
        "inventory_rows": rows,
    }


def summary_table(report: dict) -> str:
    lines = [
        f"Omarchy port report for {report['inventory']['release_tag']} ({report['inventory']['commit'][:12]})",
        f"inventory commands: {report['coverage']['inventory_commands']}, analyzed: {report['coverage']['analyzed']}, "
        f"no source available: {report['coverage']['no_source_available']}",
        "",
        f"{'script':<42} {'verdict':<9} {'unsup':>5} {'part':>5} {'supp':>5}  external commands",
        "-" * 100,
    ]
    for path, item in report["scripts"].items():
        counts = item.get("counts", {})
        externals = ", ".join(c["name"] for c in item.get("external_commands", [])[:6])
        lines.append(
            f"{path:<42} {item['verdict']:<9} {counts.get('unsupported', 0):>5} "
            f"{counts.get('partial', 0):>5} {counts.get('supported', 0):>5}  {externals}"
        )
    lines.append("-" * 100)
    lines.append("verdicts: " + ", ".join(f"{k}={v}" for k, v in report["verdicts"].items()))
    native = report.get("native_applets")
    if native:
        lines.append(
            f"native applets: {native['count']} recognized ({native['manifest_count']} in manifests), "
            f"{len(native.get('conf_dialects', []))} conf dialects, "
            f"{len(native.get('wait_until_probes', []))} wait.until probes"
        )
    hm_cov = report.get("helper_module_coverage")
    if hm_cov:
        lines.append(
            f"helper modules: {hm_cov['helpers_available']} available "
            f"({hm_cov['helpers_zero_bash']} zero-bash, {hm_cov['helpers_with_cases']} with cases, "
            f"{hm_cov['total_cases']} cases), "
            f"ranking ported: {hm_cov['ranking_helpers_ported']}/{hm_cov['ranking_helpers_total']}, "
            f"inventory helpers ported: {hm_cov['inventory_helpers_ported']}"
        )
    if report["internal_helper_ranking"]:
        lines.append(f"most-called internal helpers (calling scripts, top {TOP_HELPERS}):")
        for item in report["internal_helper_ranking"][:TOP_HELPERS]:
            tag = " [module]" if item.get("helper_module") else ""
            lines.append(f"  {item['name']:<56} {item['scripts']:>4}{tag}")
    if report["feature_scripts"]:
        lines.append("features (scripts): " + ", ".join(f"{k}={v}" for k, v in report["feature_scripts"].items()))
    return "\n".join(lines)


def compute_metrics(scripts: dict[str, dict], verdicts: dict[str, int] | None = None) -> dict:
    """Compute script-level and line-weighted portability metrics for in-scope shell scripts."""
    if verdicts is None:
        verdicts = {"portable": 0, "partial": 0, "blocked": 0}
        for item in scripts.values():
            v = item.get("verdict", "blocked")
            verdicts[v] = verdicts.get(v, 0) + 1
    portable = verdicts.get("portable", 0)
    partial = verdicts.get("partial", 0)
    blocked = verdicts.get("blocked", 0)
    out_of_scope = verdicts.get("out_of_scope", 0)
    in_scope = portable + partial + blocked

    total_lines = 0
    in_scope_lines = 0
    portable_lines = 0
    partial_lines = 0
    blocked_lines = 0
    for item in scripts.values():
        line_count = int(item.get("lines", 0) or 0)
        total_lines += line_count
        verdict = item.get("verdict")
        if verdict == "out_of_scope":
            continue
        in_scope_lines += line_count
        if verdict == "portable":
            portable_lines += line_count
        elif verdict == "partial":
            partial_lines += line_count
        elif verdict == "blocked":
            blocked_lines += line_count

    non_blocked = portable + partial
    non_blocked_lines = portable_lines + partial_lines
    return {
        "in_scope_scripts": in_scope,
        "out_of_scope_scripts": out_of_scope,
        "portable_scripts": portable,
        "partial_scripts": partial,
        "blocked_scripts": blocked,
        "portable_share": (portable / in_scope) if in_scope else 0.0,
        "portable_percent": round((portable / in_scope) * 100.0, 1) if in_scope else 0.0,
        "non_blocked_share": (non_blocked / in_scope) if in_scope else 0.0,
        "non_blocked_percent": round((non_blocked / in_scope) * 100.0, 1) if in_scope else 0.0,
        "total_lines": total_lines,
        "in_scope_lines": in_scope_lines,
        "portable_lines": portable_lines,
        "partial_lines": partial_lines,
        "blocked_lines": blocked_lines,
        "portable_line_ratio": round(portable_lines / in_scope_lines, 4) if in_scope_lines else 0.0,
        "portable_line_percent": round((portable_lines / in_scope_lines) * 100.0, 1) if in_scope_lines else 0.0,
        "non_blocked_line_ratio": round(non_blocked_lines / in_scope_lines, 4) if in_scope_lines else 0.0,
        "non_blocked_line_percent": round((non_blocked_lines / in_scope_lines) * 100.0, 1) if in_scope_lines else 0.0,
    }


def top_commands_markdown(report: dict, limit: int = TOP_COMMANDS) -> str:
    """The first `limit` external commands of the applet-demand ranking as a Markdown table."""
    lines = [
        "| Rank | Command | Scripts | Call lines | Manifest |",
        "| ---: | --- | ---: | ---: | --- |",
    ]
    for rank, item in enumerate(report["external_command_ranking"][:limit], 1):
        name = item["name"].replace("|", "\\|")
        manifest = "yes" if item["manifest"] else "no"
        lines.append(f"| {rank} | `{name}` | {item['scripts']} | {item['call_lines']} | {manifest} |")
    return "\n".join(lines)


def markdown_report(report: dict, limit: int = TOP_COMMANDS) -> str:
    """Render a deterministic Markdown report suitable for docs and CI output."""
    inv = report["inventory"]
    cov = report["coverage"]
    metrics = report.get("metrics") or compute_metrics(report.get("scripts", {}), report.get("verdicts"))
    native = report.get("native_applets", {})
    hm_cov = report.get("helper_module_coverage", {})

    in_scope = metrics["in_scope_scripts"]
    in_scope_lines = metrics["in_scope_lines"]
    portable_pct = metrics["portable_percent"]
    partial_pct = round((metrics["partial_scripts"] / in_scope) * 100.0, 1) if in_scope else 0.0
    blocked_pct = round((metrics["blocked_scripts"] / in_scope) * 100.0, 1) if in_scope else 0.0

    native_count = native.get("count", 0)
    native_manifest_count = native.get("manifest_count", 0)
    total_manifest_applets = native.get("total_manifest_applets", native_manifest_count)
    conf_count = len(native.get("conf_dialects", []))
    probe_count = len(native.get("wait_until_probes", []))

    helpers_available = hm_cov.get("helpers_available", 0)
    helpers_zero_bash = hm_cov.get("helpers_zero_bash", 0)
    helpers_with_cases = hm_cov.get("helpers_with_cases", 0)
    total_cases = hm_cov.get("total_cases", 0)
    ranking_ported = hm_cov.get("ranking_helpers_ported", 0)
    ranking_total = hm_cov.get("ranking_helpers_total", 0)
    inventory_helpers_ported = hm_cov.get("inventory_helpers_ported", 0)

    lines = [
        "# Omarchy port report",
        "",
        f"Inventory: `{inv['release_tag']}` (`{inv['commit'][:12]}`), "
        f"{cov['inventory_commands']} commands ({cov['analyzed']} analyzed, "
        f"{metrics['out_of_scope_scripts']} out of scope, "
        f"{cov['no_source_available']} without local source).",
        "",
        "## Coverage summary",
        "",
        "| Metric | Value | Notes |",
        "| --- | --- | --- |",
        f"| Inventory commands | {cov['inventory_commands']} | Pinned `{inv['release_tag']}` (`{inv['commit'][:12]}`) |",
        f"| In-scope shell scripts | {in_scope} | {metrics['out_of_scope_scripts']} non-shell out of scope, {cov['no_source_available']} without local source |",
        f"| Portable scripts | {metrics['portable_scripts']} ({portable_pct:.1f}%) | {metrics['portable_scripts']} / {in_scope} in-scope shell scripts |",
        f"| Partial scripts | {metrics['partial_scripts']} ({partial_pct:.1f}%) | Needs applet or rewrite |",
        f"| Blocked scripts | {metrics['blocked_scripts']} ({blocked_pct:.1f}%) | Contains unsupported Bash constructs |",
        f"| Portable line ratio | {metrics['portable_line_ratio']:.4f} ({metrics['portable_line_percent']:.1f}%) | {metrics['portable_lines']} / {in_scope_lines} in-scope shell lines |",
        f"| Non-blocked line ratio | {metrics['non_blocked_line_ratio']:.4f} ({metrics['non_blocked_line_percent']:.1f}%) | {metrics['portable_lines'] + metrics['partial_lines']} / {in_scope_lines} in-scope shell lines |",
        f"| Native applets recognized | {native_count} ({native_manifest_count} in manifests) | {total_manifest_applets} total `@execute-applet` manifests; {conf_count} `conf.*` dialects, {probe_count} `wait.until` probes |",
        f"| Helper modules | {helpers_available} ({helpers_zero_bash} zero-bash) | {helpers_with_cases} with cases ({total_cases} cases); {ranking_ported}/{ranking_total} ranking helpers ported; {inventory_helpers_ported} inventory helpers ported |",
    ]

    catalog = native.get("catalog", {})
    if catalog:
        by_category: dict[str, list[str]] = {}
        for applet_name, meta in sorted(catalog.items()):
            cat = meta.get("category", "other")
            by_category.setdefault(cat, []).append(applet_name)
        lines.extend([
            "",
            "## Native applets by category",
            "",
            "| Category | Count | Applets |",
            "| --- | ---: | --- |",
        ])
        for cat in sorted(by_category):
            names = ", ".join(f"`{name}`" for name in sorted(by_category[cat]))
            lines.append(f"| {cat} | {len(by_category[cat])} | {names} |")

    lines.extend([
        "",
        f"## Top {limit} external commands",
        "",
        top_commands_markdown(report, limit=limit),
    ])

    helpers = report.get("internal_helper_ranking", [])
    if helpers:
        lines.extend([
            "",
            f"## Most-called internal helpers (top {TOP_HELPERS})",
            "",
            "| Rank | Helper | Calling scripts | Manifest | Helper module |",
            "| ---: | --- | ---: | --- | --- |",
        ])
        for rank, item in enumerate(helpers[:TOP_HELPERS], 1):
            name = item["name"].replace("|", "\\|")
            manifest = "yes" if item["manifest"] else "no"
            module = "yes" if item.get("helper_module") else "no"
            lines.append(f"| {rank} | `{name}` | {item['scripts']} | {manifest} | {module} |")

    lines.extend([
        "",
        "## Reproducing",
        "",
        "```sh",
        "python3 tools/omarchy_port_report.py --markdown -",
        "python3 tools/omarchy_port_report.py --checkout <omarchy checkout> --markdown <path>",
        "```",
    ])
    return "\n".join(lines)


def feature_table() -> dict:
    """The FEATURES table as JSON-ready data: feature name -> category and Execute form."""
    return {
        name: {"category": category, "execute": execute}
        for name, (category, execute) in sorted(FEATURES.items())
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--inventory", default=DEFAULT_INVENTORY)
    parser.add_argument("--fixtures", default=DEFAULT_FIXTURES)
    parser.add_argument("--checkout", default=None)
    parser.add_argument("--manifests", default=DEFAULT_MANIFESTS)
    parser.add_argument("--helpers", default=DEFAULT_HELPERS)
    parser.add_argument("--json", default=None, help="write the full JSON report to this path")
    parser.add_argument(
        "--markdown",
        default=None,
        help="write the full deterministic Markdown report (metrics, applets, helpers, top commands) to this path (use '-' for stdout)",
    )
    parser.add_argument(
        "--top-markdown",
        default=None,
        help=f"write the top {TOP_COMMANDS} external commands as a Markdown table to this path",
    )
    parser.add_argument(
        "--features-json",
        default=None,
        help="write only the FEATURES table to this path and exit (used by the migration guide check)",
    )
    args = parser.parse_args(argv)
    if args.features_json:
        with open(args.features_json, "w", encoding="utf-8", newline="\n") as handle:
            json.dump(feature_table(), handle, indent=2, sort_keys=True)
            handle.write("\n")
        return 0
    report = build_report(args)
    if args.json:
        with open(args.json, "w", encoding="utf-8", newline="\n") as handle:
            json.dump(report, handle, indent=2, sort_keys=True)
            handle.write("\n")
    if args.top_markdown:
        with open(args.top_markdown, "w", encoding="utf-8", newline="\n") as handle:
            handle.write(top_commands_markdown(report) + "\n")
    if args.markdown == "-":
        print(markdown_report(report))
        return 0
    if args.markdown:
        with open(args.markdown, "w", encoding="utf-8", newline="\n") as handle:
            handle.write(markdown_report(report) + "\n")
    print(summary_table(report))
    return 0


if __name__ == "__main__":
    sys.exit(main())
