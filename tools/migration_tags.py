#!/usr/bin/env python3
"""Deterministic tag scanner and stage-2 review verifier for Omarchy migrations (issue #384).

Stage 1 reads shell migration scripts without running them and emits a closed set
of token-level tags per file, affected paths/services/packages, the script's echo
title, and a risk floor derived from those tags. Tags are facts about what a
script's commands name (command words, flags, write targets); they are not
judgments.

Stage 2 validates optional model/fixture summaries against a strict schema and
checks them for contradictions against the deterministic tags and risk floor.
A model stage may raise a risk class above the floor but must never lower it.
Any contradicting or schema-invalid summary falls back deterministically to the
migration's own echo title.

Closed tag set:
  sudo, pam, boot, systemd-unit, reboot-required, package-install,
  package-remove, rm-recursive, network, writes:/etc, writes:/boot,
  writes:/usr, writes:/var, writes:/opt, user-config:~/<path>

Standard library only. Output is JSON conforming to execute.migration-review/1,
keyed by each migration file's SHA-256.
"""

import argparse
import hashlib
import json
from pathlib import Path
import re
import shlex
import sys

PROTOCOL = "execute.migration-review/1"
RUN_PARTS_PROTOCOL = "execute.run-parts/1"
RUN_PARTS_STATE_FILE = "state.json"

RISK_CLASSES = (
    "none",
    "user-config-only",
    "system-config",
    "package-change",
    "boot-or-auth-sensitive",
)
RISK_RANK = {name: index for index, name in enumerate(RISK_CLASSES)}

MAX_TITLE_LEN = 80
MAX_EFFECT_LEN = 200
SUMMARY_FIELDS = frozenset({"title", "effect", "reboot_needed", "user_visible", "risk_class"})

TOP_DIRS = ("/etc", "/boot", "/usr", "/var", "/opt")
BOOT_COMMANDS = {
    "mkinitcpio", "dracut", "limine", "limine-update", "grub-mkconfig",
    "grub-install", "update-grub", "efibootmgr", "bootctl", "ukify",
}
WRAPPERS = {"sudo", "doas", "env", "exec", "nohup", "time", "command", "xargs"}
SUDO_VALUE_OPTIONS = {"-u", "-g", "-C", "-D", "-p", "-r", "-t", "-U", "-h"}
PACKAGE_INSTALL_COMMANDS = {"omarchy-pkg-add", "yay", "paru"}
PACKAGE_REMOVE_COMMANDS = {"omarchy-pkg-drop"}
PACMAN_VALUE_OPTIONS = {
    "-b", "--dbpath", "-r", "--root", "--cachedir", "--config", "--gpgdir",
    "--hookdir", "--logfile", "--arch", "--assume-installed", "--ignore",
    "--ignoregroup", "--overwrite", "--color", "--ask", "--print-format",
}
SYSTEMCTL_UNIT_SUBCOMMANDS = {
    "enable", "disable", "start", "stop", "restart", "reload",
    "try-restart", "reload-or-restart", "mask", "unmask", "preset",
    "reenable", "kill", "reset-failed", "condrestart",
}
SYSTEMCTL_VALUE_OPTIONS = {
    "-t", "--type", "--state", "-p", "--property", "-s", "--signal",
    "-H", "--host", "-M", "--machine", "--root", "--kill-whom", "-n", "--lines",
    "-o", "--output",
}
NETWORK_COMMANDS = {"curl", "wget"}
GIT_NETWORK_SUBCOMMANDS = {"clone", "fetch", "pull"}
# Every non-option operand is written.
ALL_ARG_WRITERS = {"tee", "touch", "mkdir", "rm", "rmdir", "truncate"}
WRITER_VALUE_OPTIONS = {
    "truncate": frozenset({"-s", "--size", "-r", "--reference"}),
    "mkdir": frozenset({"-m", "--mode", "-Z", "--context"}),
    "touch": frozenset({"-d", "--date", "-r", "--reference", "-t"}),
}
# The last non-option operand is written.
LAST_ARG_WRITERS = {"cp", "mv", "install", "ln"}
REDIRECT_WRITE = {">", ">>", ">|", "&>", "&>>"}
REDIRECT_OTHER = {"<", "<<", "<<<", "<<-", ">&", "<&"}
OPERATOR_TOKENS = {";", ";;", "&&", "||", "|", "&", "(", ")"}
HEREDOC = re.compile(r"<<-?\s*(['\"]?)([A-Za-z_][A-Za-z0-9_]*)\1")
ASSIGNMENT = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=")

SYSTEM_CHANGE_TAGS = frozenset({
    "sudo", "pam", "boot", "systemd-unit", "reboot-required",
    "package-install", "package-remove",
    "writes:/etc", "writes:/boot", "writes:/usr", "writes:/var", "writes:/opt",
})
PRIVILEGED_TAGS = frozenset({"sudo", "pam", "boot"})
PACKAGE_TAGS = frozenset({"package-install", "package-remove"})

CONTRADICTION_RULES = (
    (
        re.compile(
            r"\b(?:no\s+system\s+(?:changes?|modifications?)"
            r"|does\s+not\s+(?:change|modify)\s+the\s+system"
            r"|doesn't\s+(?:change|modify)\s+the\s+system"
            r"|no\s+changes?\s+to\s+the\s+system"
            r"|user[\s-]+config\s+only"
            r"|only\s+(?:touches?|updates?|changes?|modifies?)\s+user[\s-]+config"
            r"|read[\s-]+only)\b",
            re.IGNORECASE,
        ),
        SYSTEM_CHANGE_TAGS,
        "summary claims no system changes",
    ),
    (
        re.compile(
            r"\b(?:makes?\s+no\s+changes?|no\s+changes?\s+made|does\s+nothing|no[\s-]+op)\b",
            re.IGNORECASE,
        ),
        SYSTEM_CHANGE_TAGS | frozenset({"rm-recursive", "network"}),
        "summary claims no changes",
    ),
    (
        re.compile(
            r"\b(?:no\s+reboot(?:\s+required|\s+needed)?|reboot\s+(?:is\s+)?not\s+(?:required|needed)"
            r"|does\s+not\s+require\s+a?\s*reboot|doesn't\s+require\s+a?\s*reboot"
            r"|without\s+(?:a\s+)?reboot)\b",
            re.IGNORECASE,
        ),
        frozenset({"reboot-required"}),
        "summary claims no reboot is required",
    ),
    (
        re.compile(
            r"\b(?:no\s+privileged|no\s+sudo|without\s+sudo|does\s+not\s+(?:use|require)\s+sudo"
            r"|doesn't\s+(?:use|require)\s+sudo|unprivileged|no\s+root)\b",
            re.IGNORECASE,
        ),
        PRIVILEGED_TAGS,
        "summary claims no privileged operations",
    ),
    (
        re.compile(
            r"\b(?:no\s+packages?\s+(?:installed|removed|changed|modified)"
            r"|does\s+not\s+(?:install|remove)\s+(?:any\s+)?packages?"
            r"|doesn't\s+(?:install|remove)\s+(?:any\s+)?packages?)\b",
            re.IGNORECASE,
        ),
        PACKAGE_TAGS,
        "summary claims no package changes",
    ),
    (
        re.compile(
            r"\b(?:does\s+not\s+install|doesn't\s+install|without\s+installing)\b",
            re.IGNORECASE,
        ),
        frozenset({"package-install"}),
        "summary claims no package installation",
    ),
    (
        re.compile(
            r"\b(?:does\s+not\s+remove\s+(?:any\s+)?packages?|doesn't\s+remove\s+(?:any\s+)?packages?"
            r"|without\s+removing\s+(?:any\s+)?packages?)\b",
            re.IGNORECASE,
        ),
        frozenset({"package-remove"}),
        "summary claims no package removal",
    ),
    (
        re.compile(
            r"\b(?:no\s+systemd|no\s+services?\s+(?:touched|changed|restarted|enabled|disabled)"
            r"|does\s+not\s+touch\s+(?:systemd|services?)|doesn't\s+touch\s+(?:systemd|services?))\b",
            re.IGNORECASE,
        ),
        frozenset({"systemd-unit"}),
        "summary claims no systemd service changes",
    ),
    (
        re.compile(
            r"\b(?:no\s+boot\s+changes?|does\s+not\s+(?:touch|modify|affect)\s+boot"
            r"|doesn't\s+(?:touch|modify|affect)\s+boot|won't\s+affect\s+boot)\b",
            re.IGNORECASE,
        ),
        frozenset({"boot"}),
        "summary claims no boot changes",
    ),
    (
        re.compile(
            r"\b(?:no\s+(?:pam|auth)\s+changes?|does\s+not\s+(?:touch|modify|affect)\s+(?:pam|auth)"
            r"|doesn't\s+(?:touch|modify|affect)\s+(?:pam|auth))\b",
            re.IGNORECASE,
        ),
        frozenset({"pam"}),
        "summary claims no auth/PAM changes",
    ),
    (
        re.compile(
            r"\b(?:offline\b|no\s+network|without\s+network"
            r"|does\s+not\s+(?:access|use)\s+(?:the\s+)?network"
            r"|doesn't\s+(?:access|use)\s+(?:the\s+)?network)\b",
            re.IGNORECASE,
        ),
        frozenset({"network"}),
        "summary claims no network access",
    ),
    (
        re.compile(
            r"\b(?:no\s+deletions?|does\s+not\s+delete|doesn't\s+delete"
            r"|does\s+not\s+remove\s+(?:any\s+)?files|doesn't\s+remove\s+(?:any\s+)?files)\b",
            re.IGNORECASE,
        ),
        frozenset({"rm-recursive"}),
        "summary claims no file deletions",
    ),
)
ANY_CHANGE_CLAIM = re.compile(
    r"\b(?:makes?\s+no\s+changes?|no\s+changes?\s+made|does\s+nothing|no[\s-]+op)\b",
    re.IGNORECASE,
)


def _logical_lines(text):
    """Join lines that end in a backslash continuation."""
    buf = ""
    for raw in text.splitlines():
        if raw.rstrip().endswith("\\"):
            buf += raw.rstrip()[:-1] + " "
            continue
        yield buf + raw
        buf = ""
    if buf:
        yield buf


def _tokenize(line):
    lex = shlex.shlex(line, posix=True, punctuation_chars=True)
    lex.whitespace_split = True
    lex.commenters = ""
    try:
        tokens = list(lex)
    except ValueError:
        tokens = line.split()
    for index, token in enumerate(tokens):
        if token.startswith("#"):
            return tokens[:index]
    return tokens


def _segments(tokens):
    segment = []
    for token in tokens:
        if token in OPERATOR_TOKENS:
            if segment:
                yield segment
            segment = []
        else:
            segment.append(token)
    if segment:
        yield segment


def _commands(text):
    """Yield token segments for each simple command, skipping comments and heredoc bodies."""
    delimiter = None
    for line in _logical_lines(text):
        if delimiter is not None:
            if line.strip() == delimiter:
                delimiter = None
            continue
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        heredoc = HEREDOC.search(line)
        if heredoc:
            delimiter = heredoc.group(2)
        yield from _segments(_tokenize(line))


def _normalize_path(raw):
    path = raw.replace("${HOME}", "~").replace("$HOME", "~")
    if not path or "$" in path:
        return None
    return path


def _path_tags(raw, tags, paths=None):
    """Add write-target and user-config tags for a path a command writes."""
    path = _normalize_path(raw)
    if path is None:
        return
    if paths is not None and path != "/dev/null":
        paths.add(path)
    if "pam.d" in path or re.search(r"\bpam_", path):
        tags.add("pam")
    for top in TOP_DIRS:
        if path == top or path.startswith(top + "/"):
            tags.add("writes:" + top)
            break
    if path == "/boot" or path.startswith("/boot/") or path == "/efi" or path.startswith("/efi/"):
        tags.add("boot")
    if path.startswith("~/"):
        parts = [part for part in path[2:].split("/") if part]
        if parts:
            depth = 2 if parts[0] in (".config", ".local") else 1
            tags.add("user-config:~/" + "/".join(parts[:depth]))


def _sed_inplace(options):
    return any(
        (opt.startswith("-") and not opt.startswith("--") and "i" in opt)
        or opt.startswith("--in-place")
        for opt in options
    )


def _split_options_operands(args, value_options=frozenset()):
    """Separate option flags from positional operands, skipping values of known options."""
    options = []
    operands = []
    after_double_dash = False
    index = 0
    while index < len(args):
        arg = args[index]
        if after_double_dash:
            operands.append(arg)
            index += 1
            continue
        if arg == "--":
            after_double_dash = True
            index += 1
            continue
        if arg.startswith("-") and arg != "-":
            options.append(arg)
            if arg in value_options and index + 1 < len(args):
                index += 2
                continue
            index += 1
            continue
        operands.append(arg)
        index += 1
    return options, operands


def _flag_values(args, flags, short_suffix=None):
    """Extract output path values passed to flags such as curl -o or wget -qO."""
    values = []
    index = 0
    while index < len(args):
        arg = args[index]
        if arg == "--":
            break
        if arg in flags and index + 1 < len(args):
            values.append(args[index + 1])
            index += 2
            continue
        matched_eq = False
        for flag in flags:
            if flag.startswith("--") and arg.startswith(flag + "="):
                values.append(arg.split("=", 1)[1])
                matched_eq = True
                break
        if matched_eq:
            index += 1
            continue
        if (
            short_suffix
            and arg.startswith("-")
            and not arg.startswith("--")
            and arg.endswith(short_suffix)
            and index + 1 < len(args)
        ):
            values.append(args[index + 1])
            index += 2
            continue
        index += 1
    return values


def _strip_wrappers(words, tags):
    """Pop leading assignments and command wrappers, tagging sudo when invoked."""
    while words and ASSIGNMENT.match(words[0]):
        words.pop(0)
    while words and words[0] in WRAPPERS:
        wrapper = words.pop(0)
        if wrapper == "sudo":
            tags.add("sudo")
        value_opts = SUDO_VALUE_OPTIONS if wrapper == "sudo" else frozenset()
        while words and words[0].startswith("-") and words[0] != "-":
            opt = words.pop(0)
            if opt in value_opts and words:
                words.pop(0)
    return words


def _analyze(segment, tags, paths=None, services=None, packages=None):
    words = []
    index = 0
    while index < len(segment):
        token = segment[index]
        if token in REDIRECT_WRITE and index + 1 < len(segment):
            _path_tags(segment[index + 1], tags, paths)
            index += 2
            continue
        if token in REDIRECT_OTHER:
            index += 2
            continue
        words.append(token)
        index += 1

    words = _strip_wrappers(words, tags)
    if not words:
        return

    cmd, args = words[0], words[1:]
    if cmd not in ("echo", "printf"):
        if any("pam.d" in word or re.search(r"\bpam_", word) for word in words):
            tags.add("pam")

    if cmd == "systemctl":
        options, operands = _split_options_operands(args, SYSTEMCTL_VALUE_OPTIONS)
        tags.add("systemd-unit")
        if "reboot" in operands:
            tags.add("reboot-required")
        if services is not None and len(operands) >= 2 and operands[0] in SYSTEMCTL_UNIT_SUBCOMMANDS:
            for unit in operands[1:]:
                if unit and "$" not in unit:
                    services.add(unit)
        return

    if cmd == "reboot":
        tags.add("reboot-required")
        return

    if cmd == "pacman" or cmd in PACKAGE_INSTALL_COMMANDS or cmd in PACKAGE_REMOVE_COMMANDS:
        options, operands = _split_options_operands(args, PACMAN_VALUE_OPTIONS)
        if cmd == "pacman":
            is_remove = any(
                opt.startswith("--remove") or (not opt.startswith("--") and "R" in opt)
                for opt in options
            )
            is_sync = any(
                opt.startswith("--sync") or (not opt.startswith("--") and "S" in opt)
                for opt in options
            )
            if is_remove:
                tags.add("package-remove")
            if is_sync:
                tags.add("package-install")
            if packages is not None and (is_remove or is_sync):
                for pkg in operands:
                    if pkg and "$" not in pkg:
                        packages.add(pkg)
        elif cmd == "omarchy-pkg-drop":
            tags.add("package-remove")
            if packages is not None:
                for pkg in operands:
                    if pkg and "$" not in pkg:
                        packages.add(pkg)
        else:
            tags.add("package-install")
            if packages is not None:
                for pkg in operands:
                    if pkg and "$" not in pkg:
                        packages.add(pkg)
        return

    options, operands = _split_options_operands(
        args,
        WRITER_VALUE_OPTIONS.get(cmd, frozenset()),
    )

    if cmd in BOOT_COMMANDS:
        tags.add("boot")
    if cmd == "rm" and any(
        opt == "--recursive" or (not opt.startswith("--") and ("r" in opt or "R" in opt))
        for opt in options
    ):
        tags.add("rm-recursive")
    if cmd in NETWORK_COMMANDS or (cmd == "git" and operands and operands[0] in GIT_NETWORK_SUBCOMMANDS):
        tags.add("network")

    if cmd in ALL_ARG_WRITERS:
        targets = operands
    elif cmd == "sed" and _sed_inplace(options):
        targets = operands[1:]
    elif cmd in ("chmod", "chown"):
        targets = operands[1:]
    elif cmd in LAST_ARG_WRITERS:
        targets = operands[-1:]
    elif cmd == "dd":
        targets = [op[3:] for op in operands if op.startswith("of=")]
    elif cmd == "curl":
        targets = _flag_values(args, {"-o", "--output"})
    elif cmd == "wget":
        targets = _flag_values(args, {"-O", "--output-document"}, short_suffix="O")
    else:
        targets = []
    for target in targets:
        _path_tags(target, tags, paths)


def extract_facts(text):
    """Return deterministic tags and affected paths/services/packages for one script."""
    tags = set()
    paths = set()
    services = set()
    packages = set()
    for segment in _commands(text):
        _analyze(segment, tags, paths=paths, services=services, packages=packages)
    return {
        "tags": sorted(tags),
        "affected": {
            "paths": sorted(paths),
            "services": sorted(services),
            "packages": sorted(packages),
        },
    }


def extract_title(text, fallback=""):
    """Extract the script's first echo title line, bounded to MAX_TITLE_LEN characters."""
    for segment in _commands(text):
        words = []
        writes_file = False
        index = 0
        while index < len(segment):
            token = segment[index]
            if token in REDIRECT_WRITE and index + 1 < len(segment):
                if segment[index + 1] != "/dev/null":
                    writes_file = True
                index += 2
                continue
            if token in REDIRECT_OTHER:
                index += 2
                continue
            words.append(token)
            index += 1
        while words and ASSIGNMENT.match(words[0]):
            words.pop(0)
        if not words or words[0] != "echo" or writes_file:
            continue
        args = words[1:]
        while args and args[0] in ("-n", "-e", "-E", "-ne", "-en"):
            args.pop(0)
        title = " ".join(" ".join(args).split())
        if title:
            return title[:MAX_TITLE_LEN]
    return fallback[:MAX_TITLE_LEN]


def scan_text(text):
    """Return the sorted tag list for one migration script's text."""
    return extract_facts(text)["tags"]


def risk_floor(tags):
    """Deterministic risk class implied by tags. A model stage may raise it, never lower it."""
    if "boot" in tags or "pam" in tags:
        return "boot-or-auth-sensitive"
    if "package-remove" in tags or "package-install" in tags:
        return "package-change"
    if any(tag.startswith("writes:") for tag in tags):
        return "system-config"
    if any(tag.startswith("user-config:") for tag in tags):
        return "user-config-only"
    return "none"


def _max_risk(first, second):
    if RISK_RANK.get(second, -1) > RISK_RANK.get(first, -1):
        return second
    return first


def _validate_summary_schema(candidate):
    """Validate a candidate stage-2 summary dict against the strict schema."""
    errors = []
    if not isinstance(candidate, dict):
        return ["summary must be a JSON object"]
    unknown = sorted(set(candidate.keys()) - SUMMARY_FIELDS)
    if unknown:
        errors.append("unexpected summary fields: " + ", ".join(unknown))
    effect = candidate.get("effect")
    if not isinstance(effect, str) or not effect.strip():
        errors.append("effect must be a non-empty string")
    elif len(effect) > MAX_EFFECT_LEN:
        errors.append(f"effect exceeds {MAX_EFFECT_LEN} characters")
    if "title" in candidate:
        title = candidate["title"]
        if not isinstance(title, str) or not title.strip():
            errors.append("title must be a non-empty string")
        elif len(title) > MAX_TITLE_LEN:
            errors.append(f"title exceeds {MAX_TITLE_LEN} characters")
    if "reboot_needed" in candidate and not isinstance(candidate["reboot_needed"], bool):
        errors.append("reboot_needed must be a boolean")
    if "user_visible" in candidate and not isinstance(candidate["user_visible"], bool):
        errors.append("user_visible must be a boolean")
    if "risk_class" in candidate and candidate["risk_class"] not in RISK_CLASSES:
        errors.append(f"risk_class must be one of {', '.join(RISK_CLASSES)}")
    return errors


def detect_contradictions(candidate, tags):
    """Return human-readable contradictions between a valid summary and deterministic tags."""
    tag_set = set(tags)
    floor = risk_floor(tags)
    contradictions = []

    if candidate.get("reboot_needed") is False and "reboot-required" in tag_set:
        contradictions.append("reboot_needed is false but reboot-required tag is present")

    if "risk_class" in candidate and RISK_RANK[candidate["risk_class"]] < RISK_RANK[floor]:
        contradictions.append(
            f"risk_class {candidate['risk_class']!r} is below deterministic floor {floor!r}"
        )

    combined = " ".join(
        part for part in (candidate.get("title", ""), candidate.get("effect", "")) if part
    )
    for pattern, conflicting_tags, reason in CONTRADICTION_RULES:
        if pattern.search(combined):
            matched = sorted(tag_set & conflicting_tags)
            if matched:
                contradictions.append(f"{reason} (tags: {', '.join(matched)})")

    if ANY_CHANGE_CLAIM.search(combined) and not any(
        "no changes" in msg for msg in contradictions
    ):
        user_tags = sorted(t for t in tag_set if t.startswith("user-config:"))
        if user_tags:
            contradictions.append(f"summary claims no changes (tags: {', '.join(user_tags)})")

    return contradictions


def verify_summary(candidate, tags, echo_title):
    """Verify a stage-2 summary against deterministic tags, falling back on error."""
    floor = risk_floor(tags)
    default_reboot = "reboot-required" in tags
    default_user_visible = any(tag.startswith("user-config:") for tag in tags)

    if candidate is None:
        return {
            "title": echo_title,
            "summary": echo_title,
            "summary_source": "echo-title",
            "fallback_reason": None,
            "contradictions": [],
            "risk_class": floor,
            "reboot_needed": default_reboot,
            "user_visible": default_user_visible,
        }

    schema_errors = _validate_summary_schema(candidate)
    if schema_errors:
        return {
            "title": echo_title,
            "summary": echo_title,
            "summary_source": "echo-title",
            "fallback_reason": "invalid-schema",
            "contradictions": [],
            "validation_errors": schema_errors,
            "risk_class": floor,
            "reboot_needed": default_reboot,
            "user_visible": default_user_visible,
        }

    contradictions = detect_contradictions(candidate, tags)
    if contradictions:
        return {
            "title": echo_title,
            "summary": echo_title,
            "summary_source": "echo-title",
            "fallback_reason": "contradiction",
            "contradictions": contradictions,
            "risk_class": floor,
            "reboot_needed": default_reboot,
            "user_visible": default_user_visible,
        }

    accepted_title = candidate.get("title", echo_title)
    accepted_class = _max_risk(floor, candidate.get("risk_class", floor))
    return {
        "title": accepted_title,
        "summary": candidate["effect"].strip(),
        "summary_source": "model",
        "fallback_reason": None,
        "contradictions": [],
        "risk_class": accepted_class,
        "reboot_needed": candidate.get("reboot_needed", default_reboot),
        "user_visible": candidate.get("user_visible", default_user_visible),
    }


def _lookup_summary(summaries, sha256, name):
    if not summaries:
        return None
    if sha256 in summaries:
        return summaries[sha256]
    if name in summaries:
        return summaries[name]
    return None


def review_record(path, summary=None):
    """Build one SHA-256 keyed migration review record."""
    file_path = Path(path)
    data = file_path.read_bytes()
    text = data.decode("utf-8", errors="replace")
    sha256 = hashlib.sha256(data).hexdigest()
    facts = extract_facts(text)
    tags = facts["tags"]
    echo_title = extract_title(text, fallback=file_path.stem)
    verified = verify_summary(summary, tags, echo_title)
    record = {
        "name": file_path.name,
        "sha256": sha256,
        "tags": tags,
        "risk_floor": risk_floor(tags),
        "affected": facts["affected"],
        **verified,
    }
    return record


def build_report(records, directory=None, pending=None):
    """Wrap SHA-256 keyed migration records in the execute.migration-review/1 envelope."""
    by_risk_class = {name: 0 for name in RISK_CLASSES}
    contradictions = 0
    fallbacks = 0
    for record in records.values():
        cls = record["risk_class"]
        by_risk_class[cls] = by_risk_class.get(cls, 0) + 1
        if record["fallback_reason"] == "contradiction":
            contradictions += 1
        if record["fallback_reason"] is not None:
            fallbacks += 1

    report = {
        "protocol": PROTOCOL,
        "counts": {
            "total": len(records),
            "by_risk_class": by_risk_class,
            "contradictions": contradictions,
            "fallbacks": fallbacks,
        },
        "migrations": dict(sorted(records.items())),
    }
    if directory is not None:
        report["directory"] = str(directory)
    if pending is not None:
        report["pending"] = list(pending)
    return report


def _load_summaries(path):
    if path is None:
        return None
    data = json.loads(Path(path).read_text(encoding="utf-8"))
    if not isinstance(data, dict):
        raise ValueError("summaries file must contain a JSON object")
    if "summaries" in data and isinstance(data["summaries"], dict) and len(data) == 1:
        return data["summaries"]
    return data


def _resolve_pending_names(migrations_dir, state_file):
    """Resolve pending migration filenames from run-parts --pending JSON or state.json."""
    migrations_dir = Path(migrations_dir)
    if state_file is None:
        return [p.name for p in sorted(migrations_dir.glob("*.sh"))]

    if state_file == "-":
        data = json.loads(sys.stdin.read())
    else:
        state_path = Path(state_file)
        if state_path.is_dir():
            state_path = state_path / RUN_PARTS_STATE_FILE
        if not state_path.exists():
            return [p.name for p in sorted(migrations_dir.glob("*.sh"))]
        data = json.loads(state_path.read_text(encoding="utf-8"))

    if not isinstance(data, dict):
        raise ValueError("state file must contain a JSON object")

    if data.get("protocol") == RUN_PARTS_PROTOCOL and isinstance(data.get("pending"), list):
        pending = []
        for entry in data["pending"]:
            if not isinstance(entry, str):
                raise ValueError("run-parts pending entries must be strings")
            pending.append(entry)
        return pending

    return [p.name for p in sorted(migrations_dir.glob("*.sh")) if p.name not in data]


def review_pending(migrations_dir, state_file, summaries=None):
    """Review only pending migrations using run-parts --pending JSON or state.json."""
    migrations_dir = Path(migrations_dir)
    pending_names = _resolve_pending_names(migrations_dir, state_file)
    records = {}
    for name in pending_names:
        file_path = migrations_dir / name
        if not file_path.is_file():
            raise FileNotFoundError(f"pending migration not found: {file_path}")
        data = file_path.read_bytes()
        sha256 = hashlib.sha256(data).hexdigest()
        candidate = _lookup_summary(summaries, sha256, name)
        record = review_record(file_path, summary=candidate)
        records[record["sha256"]] = record
    return build_report(records, directory=migrations_dir, pending=pending_names)


def review_paths(paths, summaries=None):
    """Review migration .sh files or directories and return a report."""
    records = {}
    for path in paths:
        target = Path(path)
        files = sorted(target.glob("*.sh")) if target.is_dir() else [target]
        for file_path in files:
            sha256 = hashlib.sha256(file_path.read_bytes()).hexdigest()
            candidate = _lookup_summary(summaries, sha256, file_path.name)
            record = review_record(file_path, summary=candidate)
            records[record["sha256"]] = record
    return build_report(records)


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="Emit execute.migration-review/1 JSON keyed by each file's SHA-256."
    )
    parser.add_argument(
        "paths",
        nargs="+",
        type=Path,
        help="migration .sh files or directories of them",
    )
    parser.add_argument(
        "--pending-review",
        action="store_true",
        help="review only pending migrations using run-parts --pending JSON or state.json",
    )
    parser.add_argument(
        "--state",
        default=None,
        help="run-parts --pending JSON file, state.json, STATE_DIR, or '-' for stdin",
    )
    parser.add_argument(
        "--summaries",
        type=Path,
        default=None,
        help="optional JSON file of stage-2 model/fixture summaries keyed by SHA-256 or filename",
    )
    parser.add_argument(
        "--format",
        choices=("report", "records"),
        default="report",
        help="output envelope: 'report' (execute.migration-review/1) or flat 'records' map",
    )
    args = parser.parse_args(argv)
    summaries = _load_summaries(args.summaries)

    if args.pending_review:
        if len(args.paths) != 1:
            parser.error("--pending-review expects exactly one migrations directory")
        output = review_pending(args.paths[0], args.state, summaries=summaries)
    else:
        output = review_paths(args.paths, summaries=summaries)

    if args.format == "records":
        output = output["migrations"]

    json.dump(output, sys.stdout, indent=2, sort_keys=True)
    sys.stdout.write("\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
