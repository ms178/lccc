#!/usr/bin/env python3
"""Fail when the CI mirrors' gate invocations drift from their contracts.

The local mirror and GitHub workflows intentionally use different
orchestration, but the CONTRACTS — which programs run, with which pinned
tools, which corpora, which verdict baselines — must hold on both sides.

Three layers, weakest to strongest:

1. Path parity: every directly invoked regression shell/Python program in
   ci_local.sh must also be EXECUTED by at least one hosted workflow step,
   and (converse direction) everything hosted CI executes runs locally too.
   Mentioning a gate in a comment, a step name, or any non-run YAML field
   runs nothing and must not satisfy parity.

2. Invocation contracts (this module's core): every command-position
   invocation of a CONTRACTED program must match exactly one entry in
   INVOCATION_CONTRACTS — an exact multiset of option/value pairs, rest
   tokens and environment-assignment prefix. The check is UNIVERSAL, not
   existential: a second, non-conforming invocation of asmdiff.py next to
   the conforming one is a failure, because the non-conforming one is what
   runs ungated. Proving that *a* conforming line exists proves nothing
   about the lines around it. Each contract must also be MATCHED at least
   once per declared side — a contract nothing satisfies is a gate that no
   longer exists.

3. Execution semantics: a contracted program must sit in an active,
   non-soft step (step/job `if:` and `continue-on-error`, workflow/job/step
   `env:` channels, and the WORKFLOW's own `on:` triggers) — a gate whose
   failure cannot fail the build is not a gate, a hidden environment
   channel is a pin that was never chosen, and a workflow that never runs
   on the push/pull_request path (schedule-only, dispatch-only, no `on:` at
   all) is not coverage no matter what its steps say.

The invocation grammar is the mirrors' own: `gate NAME fast|slow`,
`env`/`/usr/bin/env` with assignments and `-u`, `timeout DUR`, `nice`,
`command`, `setsid`, `time`, `nohup`, assignment prefixes, and a `bash -c`
/ `sh -c` payload (resolved recursively, one quoted-string deep). Anything
else before the program — `echo`, `xargs`, `&&`, `if`, prose — is NOT
command position: a line that mentions a contracted program as a token but
cannot be resolved is reported as an unverifiable mention and fails, because
a gate file has no business naming these programs except to run them.

Shell-fidelity limits, stated honestly: tokens are compared after
canonicalising `${VAR}` to `$VAR` (identical expansions), and any token
whose raw spelling contains a single-quoted or backslash-escaped `$` is
refused outright (a literal `$HOME/...` path can never be the working pin).
For a contracted program that holds for every token of the invocation; for
every other line of either mirror it holds for the tokens that name a tool
of the provisioned binutils trees (PINNED_TREE), contracted or not — the
pinned assembler of a gate nobody registered is as unopenable behind single
quotes as asmdiff's.
Execution channels that hide the program inside other tokens — command
substitution, python -c payloads, encoded strings — are beyond static text
parity and belong to review of the gate files themselves; the checker pins
the grammar the mirrors actually use.

Module map (one file BY DESIGN — the whole trust model must be readable
top-to-bottom in one pass, the repo's scripts/ convention is flat single
files, and the import-audit gates keep cross-module imports a review
event; the section banners below are the module boundaries):

  sourcing model        sourced_libraries()            what is a library
  shell line model      _canonical, _Cmd,
                        _logical_command_lines,
                        _cut_shell_comment             one logical command
  command position      _reduce_head, _find_invocation the wrapper grammar
  contract registry     InvocationContract,
                        INVOCATION_CONTRACTS,
                        GUARDED_PROGRAMS,
                        PROGRAM_ENV_CHANNELS           what must run, how
  workflow model        _RunStep, workflow_run_steps,
                        run_script_bodies,
                        _load_workflow + _UniqueKeyLoader
  substring layers      check_orphaned_gates,
                        check_hosted_steps_mirrored,
                        check_fuzz_test_gate_parity    coarse presence
  contract layer        check_invocation_contracts     the universal rule
  execution semantics   check_step_guards              active/soft/env
  local registrations   gate_registrations,
                        check_gate_name_uniqueness     gate NAME fast|slow
  aggregation           main()                         all checks, one run
"""
from __future__ import annotations

import re
import shlex
import sys
from collections import Counter
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
LOCAL = ROOT / "scripts" / "ci_local.sh"
WORKFLOWS = ROOT / ".github" / "workflows"

COMMAND = re.compile(
    r"(?:tests/regression/[A-Za-z0-9_./-]+\.(?:sh|py)|"
    r"tests/linker/[A-Za-z0-9_./-]+\.(?:py|sh)|"
    r"scripts/[A-Za-z0-9_./-]+\.py|"
    r"\.github/scripts/[A-Za-z0-9_./-]+\.py)"
)

REGRESSION_DIR = ROOT / "tests" / "regression"
ALLOWLIST = ROOT / "scripts" / "ci_gate_allowlist.txt"

# `. path` / `source path` — how one shell gate pulls in a shared library.
SOURCE_RE = re.compile(r"^\s*(?:\.|source)\s+(?:\"([^\"]+)\"|'([^']+)'|(\S+))")
# `# shellcheck source=<repo-relative path>` — the repo-relative spelling of
# the same file, which the `$here/...` form cannot give us.
SHELLCHECK_SOURCE_RE = re.compile(
    r"^\s*#\s*shellcheck\s+source=(\S+)"
)


def sourced_libraries() -> set[str]:
    """Repo-relative paths that some gate script `source`s.

    A sourced file is a library, not a gate: nothing can execute it on its own,
    so requiring a hosted workflow to invoke it directly would be requiring a
    no-op.  It is covered transitively -- the gate that sources it runs in
    hosted CI, and cannot pass without the library.

    Derived by scanning, not by a naming convention.  A `lib_` prefix would
    work today and silently stop working the first time someone sources a
    helper that is not called `lib_*`, which is exactly the kind of gap this
    script exists to close.
    """
    found: set[str] = set()
    candidates: list[Path] = [LOCAL]
    candidates.extend(sorted(WORKFLOWS.glob("*.yml")))
    for directory in (REGRESSION_DIR, ROOT / "scripts", ROOT / ".github" / "scripts"):
        if directory.is_dir():
            candidates.extend(sorted(directory.glob("*.sh")))
            candidates.extend(sorted(directory.glob("*.py")))
    for path in candidates:
        try:
            text = path.read_text()
        except OSError:
            continue
        pending_directive: str | None = None
        for line in text.splitlines():
            d = SHELLCHECK_SOURCE_RE.match(line)
            if d:
                pending_directive = d.group(1)
                continue
            m = SOURCE_RE.match(line)
            if not m:
                # A directive applies only to the source statement it
                # immediately precedes; anything else (including a blank line)
                # breaks the pairing, so a stale directive can never be
                # attached to an unrelated file.
                if line.strip():
                    pending_directive = None
                continue
            raw = next((g for g in m.groups() if g), "")
            # `$here/...` and `$root/...` do not tell us where the library
            # lives, so the path cannot be recovered from the source line
            # alone.  The `# shellcheck source=<repo-relative path>` directive
            # that shellcheck already requires states it exactly, so pair the
            # two: remember the path from the nearest preceding directive and
            # attach it to the source statement that follows.
            if pending_directive:
                found.add(pending_directive)
                pending_directive = None
                continue
            tail = re.sub(r"^\$\{?[A-Za-z_][A-Za-z0-9_]*\}?/", "", raw)
            if "/" in tail:
                found.add(tail)
            elif raw.startswith(("tests/", "scripts/", ".github/")):
                found.add(raw)
    return found


# ── The shell line model ──────────────────────────────────────────────────

# `${VAR}` and `$VAR` expand identically; the contract compares the expansion
# form, so both spellings of the same path are the same token.
_BRACE_RE = re.compile(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}")


def _canonical(token: str) -> str:
    return _BRACE_RE.sub(r"$\1", token)


class _Cmd:
    """One logical shell line: shlex tokens plus their raw spellings.

    `tokens` are the values a POSIX shell would pass (quotes resolved,
    `${VAR}` canonicalised to `$VAR`); `raw` are the posix=False spellings,
    which keep the quote characters and make single-quoted `$`-paths
    distinguishable from double-quoted ones.  A line whose two tokenisations
    disagree in length, or whose raw spelling hides a `$` behind single
    quotes or a backslash, cannot be verified at all.
    """

    __slots__ = ("lineno", "tokens", "raw")

    def __init__(self, lineno: int, tokens: list[str], raw: list[str]) -> None:
        self.lineno = lineno
        self.tokens = tokens
        self.raw = raw

    def quote_problem(self) -> str | None:
        if len(self.tokens) != len(self.raw):
            return "the line tokenises differently with and without quotes"
        for r in self.raw:
            if "'" in r and "$" in r:
                return f"token {r} carries a $ inside single quotes (a literal path, never the expanding pin)"
            if "\\" in r and "$" in r:
                return f"token {r} escapes a $ (a literal path, never the expanding pin)"
        return None

    def display(self) -> str:
        return " ".join(self.raw)


# Every tool of the provisioned binutils 2.47 trees is reached through this
# prefix (scripts/ensure_gas_247.sh installs under it), in both mirrors.
PINNED_TREE = "$HOME/.cache/gas-2.47-"
_QUOTING = str.maketrans("", "", "'\"\\")


def _literal_pin(cmd: _Cmd, depth: int = 0) -> str | None:
    """The token of `cmd` that names a pinned tool the shell will not expand.

    `'$HOME/.cache/gas-2.47-.../bin/as'` and `"\\$HOME/..."` hand the tool
    a path that starts with a dollar sign. Under posix tokenisation both
    compare equal to the working spelling, so the comparison is made on the
    raw token. It is made for every line, whatever program the line runs:
    the pin of a gate without a contract fails the same way, and so does
    the `[ -x '$HOME/...' ]` that decides whether a gate runs at all.

    Judged where the token lives, as _find_invocation does: the payload of
    a `bash -c '...'` in command position is a command line of its own,
    whose outer quotes belong to the calling shell.
    """
    payload: str | None = None
    reduced = _reduce_head(cmd.tokens)
    if reduced is not None and reduced[1] == "cc" and depth < 3:
        payload = reduced[2]
    for raw in cmd.raw:
        if PINNED_TREE not in _canonical(raw.translate(_QUOTING)):
            continue
        if payload is not None and _unquoted(raw) == payload:
            try:
                tokens = shlex.split(payload, comments=True)
                inner = shlex.split(payload, comments=True, posix=False)
            except ValueError:
                return raw
            found = _literal_pin(
                _Cmd(cmd.lineno, [_canonical(t) for t in tokens], inner),
                depth + 1)
            if found is not None:
                return found
            continue
        if ("'" in raw or "\\" in raw) and "$" in raw:
            return raw
    return None


def _unquoted(raw: str) -> str | None:
    """What the shell passes for one raw token (None: more than one word)."""
    try:
        words = shlex.split(raw)
    except ValueError:
        return None
    return words[0] if len(words) == 1 else None


def _logical_command_lines(script: str) -> list[_Cmd]:
    """Every logical line of a shell script as a _Cmd.

    `\\` continuations are joined first (a wrapped invocation is ONE
    command), comments are shlex-stripped, and lines that do not tokenize
    are dropped — heredoc bodies and other non-command text live there.
    A shell-syntax-error line would fail the script itself at runtime, so
    dropping untokenizable lines cannot hide a working invocation.
    """
    out: list[_Cmd] = []
    lines = script.splitlines()
    i = 0
    while i < len(lines):
        line = lines[i]
        i += 1
        lineno = i
        while line.rstrip().endswith("\\") and i < len(lines):
            line = line.rstrip()[:-1] + " " + lines[i]
            i += 1
        if not line.strip():
            continue
        try:
            tokens = shlex.split(line, comments=True)
            raw = shlex.split(line, comments=True, posix=False)
        except ValueError:
            continue
        if tokens:
            out.append(_Cmd(lineno, [_canonical(t) for t in tokens], raw))
    return out


# ── Command position: the mirrors' wrapper grammar ─────────────────────────

_TIMEOUT_DUR = re.compile(r"\d+(\.\d+)?[smhd]?")
_ASSIGN_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_]*=.*")
_INTERPRETERS = frozenset({
    "python3", "python", "bash", "sh",
    "/bin/bash", "/usr/bin/bash", "/bin/sh", "/usr/bin/sh",
})


def _reduce_head(head: list[str]):
    """Consume the mirrors' wrapper grammar off the front of `head`.

    Returns (env_prefix, tail_kind, tail) where tail_kind is:
      'done'  — head fully consumed (wrappers/assignments only),
      'interp'— head ends with a lone interpreter (the program follows),
      'cc'    — head ends with `bash|sh -c PAYLOAD` (the payload follows),
    or None when the head is anything else — which means the program does
    not stand in command position on this line.

    Accepted wrappers, each of which runs the command unchanged:
      gate NAME fast|slow        the local mirror's registration wrapper
      env|/usr/bin/env [VAR=.. | -u NAME | --unset=NAME | -i]
      timeout DUR                GNU timeout's single duration form
      nice [-]N | nice -n N
      command [-p]
      setsid [-w|-f|-c]
      time, nohup
      VAR=value                  shell assignment prefix (any position)
    Anything else — echo, xargs, `&&`, `if`, prose — is not command
    position, and a spelling outside this list (an unknown flag, a
    two-argument timeout) is refused rather than guessed: extend the
    grammar consciously, never permissively.
    """
    env_prefix: list[str] = []
    if head[:1] == ["gate"]:
        if len(head) < 3 or head[2] not in ("fast", "slow"):
            return None
        head = head[3:]
    i = 0
    while i < len(head):
        tok = head[i]
        if tok in ("env", "/usr/bin/env"):
            i += 1
            while i < len(head):
                t = head[i]
                if _ASSIGN_RE.fullmatch(t):
                    env_prefix.append(t)
                    i += 1
                elif t in ("-i", "--ignore-environment"):
                    i += 1
                elif t in ("-u", "--unset"):
                    if i + 1 >= len(head):
                        return None
                    i += 2
                elif t.startswith("--unset="):
                    i += 1
                elif t.startswith("-"):
                    return None  # an env flag this grammar does not know
                else:
                    break  # the command `env` will run
            continue
        if tok == "timeout":
            if i + 1 >= len(head) or not _TIMEOUT_DUR.fullmatch(head[i + 1]):
                return None
            i += 2
            continue
        if tok == "nice":
            i += 1
            if i < len(head) and head[i] == "-n":
                if i + 1 >= len(head) or not re.fullmatch(r"-?\d+", head[i + 1]):
                    return None
                i += 2
            elif i < len(head) and re.fullmatch(r"-?\d+", head[i]):
                i += 1
            continue
        if tok == "command":
            i += 1
            if i < len(head) and head[i] == "-p":
                i += 1
            continue
        if tok == "setsid":
            i += 1
            while i < len(head) and head[i] in ("-w", "--wait", "-f", "--fork", "-c"):
                i += 1
            continue
        if tok in ("time", "nohup"):
            i += 1
            continue
        if _ASSIGN_RE.fullmatch(tok):
            env_prefix.append(tok)
            i += 1
            continue
        if tok in ("bash", "sh") and head[i + 1:i + 2] == ["-c"] \
                and i + 3 == len(head):
            return env_prefix, "cc", head[i + 2]
        if tok in _INTERPRETERS and i + 1 == len(head):
            return env_prefix, "interp", tok
        return None
    return env_prefix, "done", None


def _find_invocation(cmd: _Cmd, program: str, depth: int = 0):
    """(env_prefix, args, where) when `program` stands in command position.

    `where` is the _Cmd the invocation was resolved ON — the line itself,
    or the `bash -c` payload one level down — so quote fidelity is judged
    where the tokens (and their quoting) actually live.

    Returns the string "mention" when the program appears as a token on the
    line (or inside a `bash -c` payload in command position) but cannot be
    resolved — the caller reports it, because a gate file has no legitimate
    way to name these programs except to run them — and None when the
    program is not on the line at all.
    """
    tokens = cmd.tokens
    if program in tokens:
        head = tokens[: tokens.index(program)]
        reduced = _reduce_head(head)
        if reduced is None or reduced[1] == "cc":
            return "mention"
        env_prefix, _kind, _tail = reduced
        return env_prefix, tokens[tokens.index(program) + 1:], cmd
    # The program may hide one quoted-string deep inside `bash -c '...'`.
    reduced = _reduce_head(tokens)
    if reduced is not None and reduced[1] == "cc" and depth < 3:
        _env, _kind, payload = reduced
        try:
            sub_tokens = shlex.split(payload, comments=True)
            sub_raw = shlex.split(payload, comments=True, posix=False)
        except ValueError:
            return None
        if not sub_tokens:
            return None
        sub = _Cmd(cmd.lineno, [_canonical(t) for t in sub_tokens], sub_raw)
        found = _find_invocation(sub, program, depth + 1)
        if isinstance(found, tuple):
            return reduced[0] + found[0], found[1], found[2]
        return found
    return None


def program_args(tokens: list[str], program: str) -> list[str] | None:
    """Args after `program` when it stands in COMMAND position, else None.

    Convenience wrapper over _find_invocation for callers holding a plain
    token list (the mirrors' own parsers use the same convention).
    """
    found = _find_invocation(_Cmd(0, tokens, tokens), program)
    return found[1] if isinstance(found, tuple) else None


# ── The invocation-contract registry ────────────────────────────────────────
# The pinned-oracle PAIR contract, as EXACT tokens: the mirrors must spell
# the pin paths verbatim (shlex-quoted in the scripts; the token the parser
# sees is the unquoted value). Substring containment accepted lookalikes —
# .../bin/objdump-untrusted, /untrusted/$HOME/.../bin/objdump,
# .../bin/objdumps — which is precisely the unpinned-oracle class the pin
# exists to prevent, so the check is equality, not containment.
PINNED_AS = "$HOME/.cache/gas-2.47-x86_64-linux-gnu/bin/as"
PINNED_OBJDUMP = "$HOME/.cache/gas-2.47-x86_64-linux-gnu/bin/objdump"
PINNED_A64_AS = "$HOME/.cache/gas-2.47-aarch64-linux-gnu/bin/as"
PINNED_A64_OBJCOPY = "$HOME/.cache/gas-2.47-aarch64-linux-gnu/bin/objcopy"
PINNED_A64_OBJDUMP = "$HOME/.cache/gas-2.47-aarch64-linux-gnu/bin/objdump"
# GCC 16.2 as the backend job's `gcc162` step provisions it: an output of a
# step, so the text of the run body carries the expression, not a path.
HOSTED_GCC162 = "${{ steps.gcc162.outputs.bin }}"


@dataclass(frozen=True)
class InvocationContract:
    """One exact invocation shape a contracted program must run under.

    option_spec: option name -> the exact multiset of values argparse must
      see (`--file' twice with the two corpora; each oracle pin once, with
      its own value — argparse `store' is LAST-occurrence-wins, so a
      duplicate override or a value swap between two pins is a mismatch,
      not a spelling).
    rest_spec: every remaining token (flags, positionals) as an exact
      multiset — an unregistered option, an injected `--32', a dropped
      flag: all mismatches. Exact tokens also close argparse's prefix
      ABBREVIATIONS (`--filt' for `--filter'): the mirrors spell every
      option in full, so an abbreviated spelling is an unregistered token.
    env_spec: the exact multiset of VAR=value assignments that must prefix
      the command (the linker suite's PATH/I386/relocs pins; the contract
      suites' pinned-tool channels).
    sides: which mirrors the contract applies to ("local" = ci_local.sh,
      "hosted" = the workflow run bodies). Per-side contracts pin mirrors
      that legitimately differ in detail (hosted's linker run adds -v and
      --json) without weakening either side.
    local_gate: the (name, speed) registration ci_local.sh must carry for
      this contract — parsed from comment-stripped `gate NAME fast|slow'
      lines, so a comment can never satisfy it and a fast->slow demotion
      (which drops the gate from --fast runs) is a failure.
    """

    program: str
    name: str
    sides: frozenset[str]
    option_spec: dict[str, tuple[str, ...]] = field(default_factory=dict)
    rest_spec: tuple[str, ...] = ()
    env_spec: tuple[str, ...] = ()
    local_gate: tuple[str, str] | None = None


_BOTH = frozenset({"local", "hosted"})

# The encdiff corpus contract's invariant pieces: the corpus set is an
# INVARIANT, not a default — a third corpus file is a real coverage change
# that must update this contract consciously (same discipline as the
# pinned-oracle count in the parity tests). So is the checked-in verdict
# histogram (the aggregate record: BEATS -> ok-best drift, new rows,
# deleted rows and brand-new verdict classes all fail until the baseline is
# re-recorded).
ENCDIFF_CORPUS_FILES = (
    "tests/encdiff-corpus/index-fold-64.insn",
    "tests/encdiff-corpus/data16-branches-64.insn",
)
ENCDIFF_HISTOGRAM = "tests/encdiff-corpus/expected-verdicts.txt"

# The contract suites' pinned-tool channels: the real-toolchain legs must
# exercise the provisioned 2.47 pair, and under LCCC_REQUIRE_PINNED_ORACLE=1
# a missing pin is an error, not a skip — in CI a silently-skipped leg is a
# silently-untested parser.
ASMDIFF_SUITE_ENV = (
    f"ASMDIFF_TEST_AS={PINNED_AS}",
    f"ASMDIFF_TEST_OBJDUMP={PINNED_OBJDUMP}",
    "LCCC_REQUIRE_PINNED_ORACLE=1",
)
ENCDIFF_SUITE_ENV = (
    f"ENCDIFF_TEST_OBJDUMP={PINNED_OBJDUMP}",
    "LCCC_REQUIRE_PINNED_ORACLE=1",
)

# The linker suite pins GNU as 2.47 both explicitly for fixtures where GCC
# would bypass PATH and first in PATH for direct calls (the runner's distro
# GAS lacks APX/MOVRS coverage), plus fail-closed i386 multilib, the kernel
# relocs tool, and the full binutils 2.47 BFD oracle. ensure_gas_247.sh is
# configured with --disable-ld, so BFD comes from the separate binary prefix.
LINKER_ENV = (
    "LCCC_TEST_ASSEMBLER=$HOME/.cache/gas-2.47-x86_64-linux-gnu/bin/as",
    "PATH=$HOME/.cache/gas-2.47-x86_64-linux-gnu/bin:$HOME/.cache/lccc/binutils-2.47/bin:$PATH",
    "LCCC_REQUIRE_I386=1",
    "LCCC_RELOCS_TOOL=$HOME/.cache/lccc-kernel-tools/bin/relocs",
    "LCCC_BFD_LD=$HOME/.cache/lccc/binutils-2.47/bin/ld.bfd",
)

INVOCATION_CONTRACTS: tuple[InvocationContract, ...] = (
    InvocationContract(
        program="tests/regression/check_i686_param_homing.py",
        name="i686-param-homing",
        sides=_BOTH,
        option_spec={
            "--lccc": ("target/fastbuild/lccc",),
        },
        local_gate=("i686-param-homing", "fast"),
    ),
    InvocationContract(
        program="tests/regression/check_affine_consolidate.py",
        name="affine-consolidate-absorbed",
        sides=_BOTH,
        option_spec={
            "--lccc": ("target/fastbuild/lccc",),
        },
        rest_spec=("absorbed",),
        local_gate=("affine-consolidate-absorbed", "fast"),
    ),
    InvocationContract(
        # The control side proves the absorbed witnesses are non-vacuous: it
        # builds the same shapes with the pass disabled and requires them to
        # come back. Pinned as its own contract because CI runs it as its own
        # step, so a step that silently stopped running would otherwise leave
        # the absorbed gate unproven.
        program="tests/regression/check_affine_consolidate.py",
        name="affine-consolidate-control",
        sides=_BOTH,
        option_spec={
            "--lccc": ("target/fastbuild/lccc",),
        },
        rest_spec=("control",),
        local_gate=("affine-consolidate-control", "fast"),
    ),
    InvocationContract(
        program="scripts/asmdiff.py",
        name="x86-asm-diff",
        sides=_BOTH,
        option_spec={
            "--jobs": ("2",),
            "--as": (PINNED_AS,),
            "--objdump": (PINNED_OBJDUMP,),
            "--lccc": ("target/fastbuild/lccc-x86",),
        },
        local_gate=("x86-asm-diff", "fast"),
    ),
    InvocationContract(
        program="scripts/asmdiff.py",
        name="i686-asm-diff",
        sides=_BOTH,
        option_spec={
            "--jobs": ("2",),
            "--as": (PINNED_AS,),
            "--objdump": (PINNED_OBJDUMP,),
            "--lccc": ("target/fastbuild/lccc-i686",),
        },
        rest_spec=("--32",),
        local_gate=("i686-asm-diff", "fast"),
    ),
    InvocationContract(
        program="scripts/aarch64_operand_legality_matrix.py",
        name="aarch64-operand-legality-table",
        sides=_BOTH,
        option_spec={
            "--as": (PINNED_A64_AS,),
            "--objcopy": (PINNED_A64_OBJCOPY,),
        },
        rest_spec=("--check",),
        local_gate=("aarch64-operand-legality", "fast"),
    ),
    InvocationContract(
        # The capability probe's self-test only: a real probe run needs a built
        # compiler and the corpus index, so CI pins the contract, not a
        # capability list from a machine.  No PROGRAM_ENV_CHANNELS entry is
        # needed -- the probe sets LCCC_STRICT_OPTIONS itself for every
        # subprocess it starts, so a step `env:` cannot change a verdict.
        program="scripts/lccc_capability_probe.py",
        name="capability-probe-selftest",
        sides=_BOTH,
        rest_spec=("--selftest",),
        local_gate=("capability-probe-selftest", "fast"),
    ),
    InvocationContract(
        program="scripts/aarch64_operand_legality_matrix.py",
        name="aarch64-operand-legality-encoder",
        sides=_BOTH,
        option_spec={
            "--as": (PINNED_A64_AS,),
            "--objcopy": (PINNED_A64_OBJCOPY,),
            "--jobs": ("2",),
        },
        rest_spec=("--check-lccc", "target/fastbuild/lccc"),
        local_gate=("aarch64-operand-legality-encoder", "fast"),
    ),
    InvocationContract(
        program="scripts/aarch64_encoder_differential.py",
        name="aarch64-oracle-selftest",
        sides=_BOTH,
        option_spec={
            "--gas": (PINNED_A64_AS,),
            "--objdump": (PINNED_A64_OBJDUMP,),
            "--objcopy": (PINNED_A64_OBJCOPY,),
            "--lccc": ("target/fastbuild/lccc",),
        },
        rest_spec=("--self-test-only",),
        local_gate=("aarch64-oracle-selftest", "fast"),
    ),
    InvocationContract(
        program="scripts/aarch64_legality_probe_differ.py",
        name="aarch64-legality-probe",
        sides=_BOTH,
        option_spec={
            "--lccc": ("target/fastbuild/lccc",),
            "--as": (PINNED_A64_AS,),
            "--objcopy": (PINNED_A64_OBJCOPY,),
        },
        local_gate=("aarch64-legality-probe", "fast"),
    ),
    InvocationContract(
        program="scripts/aarch64_family_sweeps.py",
        name="aarch64-family-sweeps",
        sides=_BOTH,
        option_spec={
            "--lccc": ("target/fastbuild/lccc",),
            "--as": (PINNED_A64_AS,),
            "--objcopy": (PINNED_A64_OBJCOPY,),
        },
        local_gate=("aarch64-family-sweeps", "fast"),
    ),
    InvocationContract(
        program="scripts/aarch64_sysreg_table.py",
        name="aarch64-sysreg-table",
        sides=_BOTH,
        option_spec={
            "--as": (PINNED_A64_AS,),
            "--objcopy": (PINNED_A64_OBJCOPY,),
            "--lccc": ("target/fastbuild/lccc",),
        },
        rest_spec=("--check",),
        local_gate=("aarch64-sysreg-table", "fast"),
    ),
    InvocationContract(
        program="scripts/encdiff.py",
        name="encdiff-corpus",
        sides=_BOTH,
        option_spec={
            "--lccc": ("target/fastbuild/lccc-x86",),
            "--as": (PINNED_AS,),
            "--objdump": (PINNED_OBJDUMP,),
            "--expect-histogram": (ENCDIFF_HISTOGRAM,),
            "--file": ENCDIFF_CORPUS_FILES,
        },
        rest_spec=("--offline", "--quiet"),
        local_gate=("encdiff-corpus", "fast"),
    ),
    InvocationContract(
        program="scripts/ensure_gas_247.sh",
        name="gas-provision",
        sides=_BOTH,
        rest_spec=("x86_64-linux-gnu",),
        local_gate=("asm-diff-oracle-gas-2.47", "fast"),
    ),
    InvocationContract(
        program="scripts/ensure_gas_247.sh",
        name="gas-provision-aarch64",
        sides=_BOTH,
        rest_spec=("aarch64-linux-gnu",),
        local_gate=("a64-gas-provision", "fast"),
    ),
    InvocationContract(
        program="scripts/ensure_gas_247.sh",
        name="gas-self-test",
        sides=_BOTH,
        rest_spec=("--self-test",),
        local_gate=("gas-oracle-pair-self-test", "fast"),
    ),
    InvocationContract(
        program="scripts/ensure_binutils_247_binary.sh",
        name="linker-bfd-oracle",
        sides=_BOTH,
        option_spec={"--prefix": ("$HOME/.cache/lccc/binutils-2.47",)},
        local_gate=("linker-bfd-oracle", "fast"),
    ),
    InvocationContract(
        program="scripts/ensure_binutils_247_binary.sh",
        name="linker-bfd-oracle-cache-verify",
        sides=frozenset({"hosted"}),
        option_spec={"--prefix": ("$HOME/.cache/lccc/binutils-2.47",)},
        rest_spec=("--verify-only",),
    ),
    InvocationContract(
        program="tests/regression/check_popcount_loop_contract.py",
        name="popcount-loop-contract",
        sides=frozenset({"local"}),
        local_gate=("popcount-loop-contract", "fast"),
    ),
    InvocationContract(
        program="tests/regression/check_popcount_loop_contract.py",
        name="popcount-loop-runtime",
        sides=frozenset({"hosted"}),
        rest_spec=("--run",),
    ),
    InvocationContract(
        program="tests/regression/check_arm_address_contract.py",
        name="arm-address-contract",
        sides=_BOTH,
        env_spec=("CCC_ARM=target/fastbuild/lccc-arm",),
        local_gate=("arm-address-contract", "fast"),
    ),
    InvocationContract(
        program="tests/regression/check_arm_popcount_contract.py",
        name="arm-popcount-contract",
        sides=frozenset({"local"}),
        env_spec=("CCC_ARM=target/fastbuild/lccc-arm",),
        local_gate=("arm-popcount-contract", "fast"),
    ),
    InvocationContract(
        program="tests/regression/check_arm_popcount_contract.py",
        name="arm-popcount-runtime",
        sides=frozenset({"hosted"}),
        rest_spec=("--run",),
        env_spec=("CCC_ARM=target/fastbuild/lccc-arm",),
    ),
    InvocationContract(
        program="scripts/test_asmdiff.py",
        name="asmdiff-semantic-validation",
        sides=_BOTH,
        env_spec=ASMDIFF_SUITE_ENV,
        local_gate=("asmdiff-semantic-validation", "fast"),
    ),
    InvocationContract(
        program="scripts/test_encdiff.py",
        name="encdiff-semantic-validation",
        sides=_BOTH,
        env_spec=ENCDIFF_SUITE_ENV,
        local_gate=("encdiff-semantic-validation", "fast"),
    ),
    InvocationContract(
        program="tests/regression/check_pr824_boundaries.py",
        name="pr824-boundaries",
        sides=_BOTH,
        option_spec={"--lccc": ("target/fastbuild/lccc",),
                     "--json": ("target/redteam/boundaries.json",)},
        rest_spec=("--cross",),
        local_gate=("pr824-boundaries", "fast"),
    ),
    InvocationContract(
        program="tests/regression/check_alloca_builtins.py",
        name="alloca-builtins",
        sides=_BOTH,
        option_spec={"--lccc": ("target/fastbuild/lccc",), "--gcc": ("gcc-16",),
                     "--clang": ("${CLANG:-clang-23}",)},
        rest_spec=("--m32", "--cross"),
        local_gate=("alloca-builtins", "fast"),
    ),
    InvocationContract(
        program="tests/regression/check_library_fold_cross.py",
        name="library-fold-cross",
        sides=_BOTH,
        option_spec={"--lccc": ("target/fastbuild/lccc",),
                     "--json": ("target/library-fold-cross.json",)},
        local_gate=("library-fold-cross", "fast"),
    ),
    InvocationContract(
        program="tests/regression/measure_library_fold.py",
        name="library-measure-local",
        sides=frozenset({"local"}),
        option_spec={"--lccc": ("$LCCC",), "--gcc": ("${GCC16:-gcc-16}",),
                     "--clang": ("$HOME/.cache/lccc/llvm-oracle-23.1.7/bin/clang",),
                     "--icx": ("$icx",), "--reps": ("9",),
                     "--json": ("target/library-fold-measure.json",)},
        local_gate=("ipa-pta-live-range", "fast"),
    ),
    InvocationContract(
        program="tests/regression/measure_library_fold.py",
        name="library-measure-hosted",
        sides=frozenset({"hosted"}),
        option_spec={"--lccc": ("target/fastbuild/lccc",), "--gcc": ("gcc-16",),
                     "--clang": ("$HOME/.cache/lccc/llvm-oracle-23.1.7/bin/clang",),
                     "--icx": ("$LCCC_ICX_BIN",), "--reps": ("9",),
                     "--json": ("target/library-fold-measure.json",)},
    ),
    InvocationContract(
        program="scripts/ci_publish_evidence.py",
        name="library-evidence-job-budget",
        sides=_BOTH,
        option_spec={"--parts": ("2",), "--reserved-notices": ("12",)},
        rest_spec=("target/library-fold-measure.json", "target/library-roi-controls.json", "--check-budget"),
        local_gate=("ipa-pta-live-range", "fast"),
    ),
    *(InvocationContract(
        program="scripts/ci_publish_evidence.py",
        name=f"library-evidence-{label.lower()}-{part}",
        sides=_BOTH,
        option_spec={"--label": (label,), "--parts": ("2",), "--part": (str(part),)},
        rest_spec=(report,),
        local_gate=("ipa-pta-live-range", "fast"),
    ) for label, report in (("LIBRARY_MEASURE", "target/library-fold-measure.json"),
                            ("LIBRARY_ROI", "target/library-roi-controls.json"))
      for part in range(2)),
    InvocationContract(
        program="tests/regression/check_library_fold.py",
        name="library-fold-local",
        sides=frozenset({"local"}),
        option_spec={"--lccc": ("$LCCC",), "--gcc": ("${GCC16:-gcc-16}",),
                     "--json": ("target/library-fold.json",)},
        rest_spec=("--require-cross",),
        local_gate=("library-fold", "fast"),
    ),
    InvocationContract(
        program="tests/regression/check_library_fold.py",
        name="library-fold-hosted",
        sides=frozenset({"hosted"}),
        option_spec={"--lccc": ("target/fastbuild/lccc",), "--gcc": ("gcc-16",),
                     "--json": ("$RUNNER_TEMP/library-fold.json",)},
        rest_spec=("--require-cross",),
    ),
    InvocationContract(
        program="tests/regression/check_backlog50_expressions.py",
        name="backlog50-expressions-local",
        sides=frozenset({"local"}),
        option_spec={"--lccc": ("$LCCC",), "--gcc": ("${GCC16:-gcc-16}",),
                     "--json": ("target/backlog50-expressions.json",)},
        rest_spec=("--require-cross",),
        local_gate=("backlog50-expressions", "fast"),
    ),
    InvocationContract(
        program="tests/regression/check_backlog50_expressions.py",
        name="backlog50-expressions-hosted",
        sides=frozenset({"hosted"}),
        option_spec={"--lccc": ("target/fastbuild/lccc",), "--gcc": ("gcc-16",),
                     "--json": ("$RUNNER_TEMP/backlog50-expressions.json",)},
        rest_spec=("--require-cross",),
    ),
    InvocationContract(
        program="tests/regression/check_backlog50_contracts.py",
        name="backlog50-contracts-local",
        sides=frozenset({"local"}),
        option_spec={"--lccc": ("$LCCC",), "--gcc": ("${GCC16:-gcc-16}",),
                     "--json": ("target/backlog50-contracts.json",)},
        rest_spec=("--require-cross",),
        local_gate=("backlog50-contracts", "fast"),
    ),
    InvocationContract(
        program="tests/regression/check_backlog50_contracts.py",
        name="backlog50-contracts-hosted",
        sides=frozenset({"hosted"}),
        option_spec={"--lccc": ("target/fastbuild/lccc",), "--gcc": ("gcc-16",),
                     "--json": ("$RUNNER_TEMP/backlog50-contracts.json",)},
        rest_spec=("--require-cross",),
    ),
    InvocationContract(
        program="tests/regression/check_backlog50_followups.py",
        name="backlog50-followups-local",
        sides=frozenset({"local"}),
        option_spec={"--lccc": ("$LCCC",), "--gcc": ("${GCC16:-gcc-16}",),
                     "--json": ("target/backlog50-followups.json",)},
        rest_spec=("--require-cross",),
        local_gate=("backlog50-followups", "fast"),
    ),
    InvocationContract(
        program="tests/regression/check_backlog50_followups.py",
        name="backlog50-followups-hosted",
        sides=frozenset({"hosted"}),
        option_spec={"--lccc": ("target/fastbuild/lccc",), "--gcc": ("gcc-16",),
                     "--json": ("$RUNNER_TEMP/backlog50-followups.json",)},
        rest_spec=("--require-cross",),
    ),
    InvocationContract(
        program="scripts/test_ci_resources.py",
        name="ci-resource-isolation",
        sides=_BOTH,
        local_gate=("ci-resource-isolation", "fast"),
    ),
    InvocationContract(
        program="scripts/test_ci_gate_parity.py",
        name="ci-parity-self-test",
        sides=_BOTH,
        local_gate=("ci-asm-diff-parity-self-test", "fast"),
    ),
    InvocationContract(
        program="scripts/check_ci_gate_parity.py",
        name="ci-parity",
        sides=_BOTH,
        local_gate=("ci-gate-parity", "fast"),
    ),
    InvocationContract(
        program="tests/linker/run_linker_tests.py",
        name="linker-suite",
        sides=frozenset({"local"}),
        option_spec={"--lccc": ("target/fastbuild/lccc",)},
        rest_spec=("--strict",),
        env_spec=LINKER_ENV,
        local_gate=("linker-suite", "fast"),
    ),
    InvocationContract(
        program="tests/linker/run_linker_tests.py",
        name="linker-suite",
        sides=frozenset({"hosted"}),
        option_spec={
            "--lccc": ("target/fastbuild/lccc",),
            "--json": ("$RUNNER_TEMP/linker-results.json",),
        },
        rest_spec=("--strict", "-v"),
        env_spec=LINKER_ENV,
    ),
    InvocationContract(
        program="tests/linker/setup_kernel_tools.sh",
        name="kernel-relocs-tool",
        sides=_BOTH,
        rest_spec=("--prefix", "$HOME/.cache/lccc-kernel-tools"),
        local_gate=("kernel-relocs-tool", "fast"),
    ),
    # ── SV-03 / range-gated Cast evidence: exact invocation contracts ──────
    # Local mirrors use the env-var pins (`$LCCC`, `${GCC16:-gcc-16}`, ...);
    # hosted shard-b uses literal paths; the authenticated ICX lane adds the
    # strict --require-icx fourth oracle.  Every shape is pinned separately:
    # a dropped --cases 82, a weakened --require-icx, or a swapped oracle
    # path fails parity instead of quietly shrinking the matrix.
    InvocationContract(
        program="scripts/check_cond_load_sink_cross_arch.py",
        name="cond-load-sink-cross-arch-selftest",
        sides=_BOTH,
        rest_spec=("--self-test",),
        local_gate=("cond-load-sink-cross-arch-contracts", "fast"),
    ),
    InvocationContract(
        program="scripts/check_cond_load_sink_cross_arch.py",
        name="cond-load-sink-cross-arch-full-local",
        sides=frozenset({"local"}),
        option_spec={
            "--clang": ("${CLANG23:-clang-23}",),
            "--json": ("target/cond-load-sink-cross-arch.json",),
        },
        local_gate=("cond-load-sink-cross-arch", "fast"),
    ),
    InvocationContract(
        program="scripts/check_cond_load_sink_cross_arch.py",
        name="cond-load-sink-cross-arch-full-hosted",
        sides=frozenset({"hosted"}),
        option_spec={
            "--clang": ("$CLANG",),
            "--json": ("target/cond-load-sink-cross-arch.json",),
        },
    ),
    InvocationContract(
        program="tests/regression/check_cond_load_sink_matrix.py",
        name="cond-load-sink-matrix-selftest",
        sides=_BOTH,
        rest_spec=("--self-test",),
        local_gate=("cond-load-sink-matrix-contracts", "fast"),
    ),
    InvocationContract(
        program="tests/regression/check_cond_load_sink_matrix.py",
        name="cond-load-sink-matrix-local",
        sides=frozenset({"local"}),
        option_spec={
            "--cases": ("82",),
            "--lccc": ("$LCCC",),
            "--gcc": ("${GCC16:-gcc-16}",),
            "--clang": ("${CLANG23:-clang-23}",),
            "--json": ("target/cond-load-sink-matrix.json",),
        },
        local_gate=("cond-load-sink-matrix", "fast"),
    ),
    InvocationContract(
        program="tests/regression/check_cond_load_sink_matrix.py",
        name="cond-load-sink-matrix-hosted",
        sides=frozenset({"hosted"}),
        option_spec={
            "--cases": ("82",),
            "--lccc": ("target/fastbuild/lccc",),
            "--gcc": ("gcc-16",),
            "--clang": ("$CLANG",),
            "--json": ("target/cond-load-sink-matrix.json",),
        },
    ),
    InvocationContract(
        program="tests/regression/check_cond_load_sink_matrix.py",
        name="cond-load-sink-matrix-icx",
        sides=frozenset({"hosted"}),
        option_spec={
            "--cases": ("82",),
            "--lccc": ("target/fastbuild/lccc",),
            "--gcc": ("$GCC16",),
            "--clang": ("$CLANG",),
            "--icx": ("$LCCC_ICX_BIN",),
            "--json": ("intel-evidence/cond-load-sink-matrix.json",),
        },
        rest_spec=("--require-icx",),
    ),
    InvocationContract(
        program="scripts/check_same_width_cast_range.py",
        name="same-width-cast-range-selftest",
        sides=_BOTH,
        rest_spec=("--self-test",),
        local_gate=("same-width-cast-range-contracts", "fast"),
    ),
    InvocationContract(
        program="scripts/check_same_width_cast_range.py",
        name="same-width-cast-range-local",
        sides=frozenset({"local"}),
        option_spec={
            "--lccc": ("$LCCC",),
            "--gcc": ("${GCC16:-gcc-16}",),
            "--clang": ("${CLANG23:-clang-23}",),
            "--json": ("target/same-width-cast-range.json",),
        },
        local_gate=("same-width-cast-range", "fast"),
    ),
    InvocationContract(
        program="scripts/check_same_width_cast_range.py",
        name="same-width-cast-range-hosted",
        sides=frozenset({"hosted"}),
        option_spec={
            "--lccc": ("target/fastbuild/lccc",),
            "--gcc": ("gcc-16",),
            "--clang": ("$CLANG",),
            "--json": ("target/same-width-cast-range.json",),
        },
    ),
    InvocationContract(
        program="scripts/check_same_width_cast_range.py",
        name="same-width-cast-range-icx",
        sides=frozenset({"hosted"}),
        option_spec={
            "--lccc": ("target/fastbuild/lccc",),
            "--gcc": ("$GCC16",),
            "--clang": ("$CLANG",),
            "--icx": ("$LCCC_ICX_BIN",),
            "--json": ("intel-evidence/same-width-cast-range.json",),
        },
        rest_spec=("--require-icx",),
    ),
    InvocationContract(
        program="scripts/check_cond_load_sink_best_tools.py",
        name="cond-load-sink-best-tools-selftest",
        sides=_BOTH,
        rest_spec=("--self-test",),
        local_gate=("cond-load-sink-best-tools-contracts", "fast"),
    ),
    InvocationContract(
        program="scripts/check_cond_load_sink_best_tools.py",
        name="cond-load-sink-best-tools-local",
        sides=frozenset({"local"}),
        option_spec={
            "--lccc": ("$LCCC",),
            "--gcc": ("${GCC16:-gcc-16}",),
            "--clang": ("${CLANG23:-clang-23}",),
            "--json": ("target/cond-load-sink-best-tools.json",),
        },
        local_gate=("cond-load-sink-best-tools", "fast"),
    ),
    InvocationContract(
        program="scripts/check_cond_load_sink_best_tools.py",
        name="cond-load-sink-best-tools-hosted",
        sides=frozenset({"hosted"}),
        option_spec={
            "--lccc": ("target/fastbuild/lccc",),
            "--gcc": ("gcc-16",),
            "--clang": ("$CLANG",),
            "--json": ("target/cond-load-sink-best-tools.json",),
        },
    ),
    # The guarded-folds rewrite shares the same-width Cast proof with the
    # SV-03 range gates, so its local, hosted and authenticated-vendor
    # invocations are pinned separately.  Dropping the Clang pin, silently
    # accepting a wrong ICX release, or weakening --require-icx fails parity.
    InvocationContract(
        program="tests/regression/check_llvm_guarded_folds.py",
        name="llvm-guarded-folds-local",
        sides=frozenset({"local"}),
        option_spec={
            "--clang": ("${CLANG:-clang-23}",),
        },
        local_gate=("llvm-guarded-folds", "fast"),
    ),
    InvocationContract(
        program="tests/regression/check_llvm_guarded_folds.py",
        name="llvm-guarded-folds-hosted",
        sides=frozenset({"hosted"}),
        option_spec={
            "--clang": ("$CLANG",),
        },
    ),
    InvocationContract(
        program="tests/regression/check_llvm_guarded_folds.py",
        name="llvm-guarded-folds-icx",
        sides=frozenset({"hosted"}),
        option_spec={
            "--clang": ("$CLANG",),
            "--icx": ("$LCCC_ICX_BIN",),
        },
        rest_spec=("--require-icx",),
    ),
    InvocationContract(
        program="scripts/check_cond_load_sink_best_tools.py",
        name="cond-load-sink-best-tools-icx",
        sides=frozenset({"hosted"}),
        option_spec={
            "--lccc": ("target/fastbuild/lccc",),
            "--gcc": ("$GCC16",),
            "--clang": ("$CLANG",),
            "--icx": ("$LCCC_ICX_BIN",),
            "--json": ("intel-evidence/cond-load-sink-best-tools.json",),
        },
        rest_spec=("--require-icx",),
    ),
    # ── The x86 intrinsic differentials against GCC 16.2 ───────────────────
    # The verdict of these three gates is the reference compiler's. Without
    # `--check` the census and the value differential report and return 0;
    # with another GCC they compare against another compiler's headers; and
    # the value differential asks GNU as 2.47 whether lccc's assembly is
    # assembly, which the assembler of the runner image answers differently
    # for every instruction newer than itself. The local mirror names the
    # compilers through its variables, the hosted job through the step that
    # provisions GCC 16.2.
    InvocationContract(
        program="scripts/check_x86_prefetch.py",
        name="x86-prefetch-instructions-local",
        sides=frozenset({"local"}),
        option_spec={"--gcc": ("${GCC16:-gcc-16}",)},
        rest_spec=("$LCCC",),
        local_gate=("x86-prefetch-instructions", "fast"),
    ),
    InvocationContract(
        program="scripts/check_x86_prefetch.py",
        name="x86-prefetch-instructions-hosted",
        sides=frozenset({"hosted"}),
        option_spec={"--gcc": (HOSTED_GCC162,)},
        rest_spec=("target/fastbuild/lccc",),
    ),
    InvocationContract(
        program="scripts/x86_intrinsic_census.py",
        name="x86-intrinsic-census-local",
        sides=frozenset({"local"}),
        option_spec={"--lccc": ("$LCCC",), "--gcc": ("${GCC16:-gcc-16}",)},
        rest_spec=("--check",),
        local_gate=("x86-intrinsic-census", "fast"),
    ),
    InvocationContract(
        program="scripts/x86_intrinsic_census.py",
        name="x86-intrinsic-census-hosted",
        sides=frozenset({"hosted"}),
        option_spec={"--lccc": ("target/fastbuild/lccc",),
                     "--gcc": (HOSTED_GCC162,)},
        rest_spec=("--check",),
    ),
    InvocationContract(
        program="scripts/x86_intrinsic_types.py",
        name="x86-intrinsic-types-local",
        sides=frozenset({"local"}),
        option_spec={"--lccc": ("$LCCC",), "--gcc": ("${GCC16:-gcc-16}",)},
        rest_spec=("--check",),
        local_gate=("x86-intrinsic-types", "fast"),
    ),
    InvocationContract(
        program="scripts/x86_intrinsic_types.py",
        name="x86-intrinsic-types-hosted",
        sides=frozenset({"hosted"}),
        option_spec={"--lccc": ("target/fastbuild/lccc",),
                     "--gcc": (HOSTED_GCC162,)},
        rest_spec=("--check",),
    ),
    InvocationContract(
        program="scripts/operand_constraint_matrix.py",
        name="operand-constraint-matrix-self-test",
        sides=_BOTH,
        rest_spec=("--self-test",),
        local_gate=("operand-constraint-matrix-self-test", "fast"),
    ),
    InvocationContract(
        program="scripts/operand_constraint_matrix.py",
        name="operand-constraint-matrix-local",
        sides=frozenset({"local"}),
        option_spec={"--lccc": ("$LCCC",), "--gcc": ("${GCC16:-gcc-16}",)},
        rest_spec=("--check",),
        local_gate=("operand-constraint-matrix", "slow"),
    ),
    InvocationContract(
        program="scripts/operand_constraint_matrix.py",
        name="operand-constraint-matrix-hosted",
        sides=frozenset({"hosted"}),
        option_spec={"--lccc": ("target/fastbuild/lccc",),
                     "--gcc": (HOSTED_GCC162,)},
        rest_spec=("--check",),
    ),
    # `--check` alone is the gate: the script's PLAN, both targets, optimized
    # and not. `--target`, `--opt=`, `--no-chains` or `--limit` select one
    # configuration of it and are unregistered tokens here.
    InvocationContract(
        program="scripts/arithmetic_conversion_matrix.py",
        name="arithmetic-conversion-matrix-self-test",
        sides=_BOTH,
        rest_spec=("--self-test",),
        local_gate=("arithmetic-conversion-matrix-self-test", "fast"),
    ),
    InvocationContract(
        program="scripts/arithmetic_conversion_matrix.py",
        name="arithmetic-conversion-matrix-local",
        sides=frozenset({"local"}),
        option_spec={"--lccc": ("$LCCC",), "--gcc": ("${GCC16:-gcc-16}",)},
        rest_spec=("--check",),
        local_gate=("arithmetic-conversion-matrix", "slow"),
    ),
    InvocationContract(
        program="scripts/arithmetic_conversion_matrix.py",
        name="arithmetic-conversion-matrix-hosted",
        sides=frozenset({"hosted"}),
        option_spec={"--lccc": ("target/fastbuild/lccc",),
                     "--gcc": (HOSTED_GCC162,)},
        rest_spec=("--check",),
    ),
    InvocationContract(
        program="scripts/x86_intrinsic_values.py",
        name="x86-intrinsic-values-local",
        sides=frozenset({"local"}),
        option_spec={"--lccc": ("$LCCC",), "--gcc": ("${GCC16:-gcc-16}",),
                     "--as": (PINNED_AS,)},
        rest_spec=("--check",),
        local_gate=("x86-intrinsic-values", "slow"),
    ),
    InvocationContract(
        program="scripts/x86_intrinsic_values.py",
        name="x86-intrinsic-values-hosted",
        sides=frozenset({"hosted"}),
        option_spec={"--lccc": ("target/fastbuild/lccc",),
                     "--gcc": (HOSTED_GCC162,), "--as": (PINNED_AS,)},
        rest_spec=("--check",),
    ),
    # The same tool for a processor every runner executes: `native` tests
    # whichever lowering the machine of the day selects.
    InvocationContract(
        program="scripts/x86_intrinsic_values.py",
        name="x86-intrinsic-values-v3-local",
        sides=frozenset({"local"}),
        option_spec={"--lccc": ("$LCCC",), "--gcc": ("${GCC16:-gcc-16}",),
                     "--as": (PINNED_AS,), "--target": ("x86-64-v3",)},
        rest_spec=("--check", "--levels=-O2"),
        local_gate=("x86-intrinsic-values-v3", "slow"),
    ),
    InvocationContract(
        program="scripts/x86_intrinsic_values.py",
        name="x86-intrinsic-values-v3-hosted",
        sides=frozenset({"hosted"}),
        option_spec={"--lccc": ("target/fastbuild/lccc",),
                     "--gcc": (HOSTED_GCC162,), "--as": (PINNED_AS,),
                     "--target": ("x86-64-v3",)},
        rest_spec=("--check", "--levels=-O2"),
    ),
)

# The programs under invocation contract — derived, never hand-maintained:
# a contract added to the registry is automatically held to the workflow
# execution semantics (check_step_guards) and to the universal rule.
GUARDED_PROGRAMS = tuple(sorted({c.program for c in INVOCATION_CONTRACTS}))

# Hidden environment channels per contracted program: variables whose value
# a step/job/workflow `env:` must NOT set while the program runs, because
# they override what the invocation's own pins chose. The differential
# tools' argparse-default channels (LCCC*), the provisioner's cache
# redirects (GAS_DL_DIR/GAS_CACHE can point provisioning at a doctored
# tarball or source tree), the encdiff suite's import-time objdump default,
# the linker suite's compiler/reference channels — and the suites' own
# pinned-tool channels, which the contracts require on the COMMAND LINE
# (where a shell assignment prefix wins over any exported value) so that a
# step env of the same name can only ever be dead weight.
PROGRAM_ENV_CHANNELS: dict[str, frozenset[str]] = {
    "tests/regression/check_arm_address_contract.py": frozenset(
        {"CCC_ARM", "PYTHONOPTIMIZE"}),
    "tests/regression/check_arm_popcount_contract.py": frozenset(
        {"CCC_ARM", "PYTHONOPTIMIZE"}),
    "scripts/asmdiff.py": frozenset(
        {"LCCC", "LCCC_GAS", "LCCC_OBJCOPY", "LCCC_OBJDUMP"}),
    "scripts/encdiff.py": frozenset(
        {"LCCC", "LCCC_GAS", "LCCC_OBJCOPY", "LCCC_OBJDUMP"}),
    "scripts/test_encdiff.py": frozenset(
        {"LCCC_OBJDUMP", "ENCDIFF_TEST_OBJDUMP"}),
    "scripts/test_asmdiff.py": frozenset(
        {"ASMDIFF_TEST_AS", "ASMDIFF_TEST_OBJDUMP"}),
    "scripts/ensure_gas_247.sh": frozenset({"GAS_DL_DIR", "GAS_CACHE"}),
    "tests/linker/run_linker_tests.py": frozenset(
        {"LCCC_BIN", "LINKTEST_CC", "LINKTEST_CXX", "LCCC_TEST_ASSEMBLER"}),
    # These harnesses pin their oracles on the command line; a hidden
    # kill-switch or cache-prefix channel could silently change a verdict.
    "scripts/check_same_width_cast_range.py": frozenset(
        {"CCC_SIMPLIFY_SKIP", "CCC_VERIFY_IR", "CCC_VALIDATE_SSA",
         "LCCC_AGENT_CACHE_PREFIX", "LCCC_QEMU_PREFIX", "CLANG", "CLANG23"}),
    "scripts/check_cond_load_sink_cross_arch.py": frozenset(
        {"LCCC_AGENT_CACHE_PREFIX", "LCCC_QEMU_PREFIX",
         "CCC_NO_COND_LOAD_SINK", "CLANG", "CLANG23"}),
    "scripts/check_cond_load_sink_best_tools.py": frozenset(
        {"CCC_SIMPLIFY_SKIP", "CCC_NO_COND_LOAD_SINK",
         "LCCC_AGENT_CACHE_PREFIX", "CLANG", "CLANG23"}),
    "tests/regression/check_cond_load_sink_matrix.py": frozenset(
        {"CCC_NO_COND_LOAD_SINK", "CLANG", "CLANG23"}),
    "tests/regression/check_llvm_guarded_folds.py": frozenset(
        {"CCC_SIMPLIFY_SKIP", "CCC_DISABLE_PASSES", "CCC_VERIFY_IR",
         "CCC_VERIFY_REGALLOC", "CCC_NO_PEEPHOLE", "LCCC_AGENT_CACHE_PREFIX",
         "GCC", "CLANG", "CLANG23", "ICX", "LCCC_ICX_BIN"}),
    # `GCC` is the default of --gcc in all three; the contracts spell the
    # option, so a step that sets the variable too sets nothing.
    "scripts/check_x86_prefetch.py": frozenset({"GCC"}),
    "scripts/x86_intrinsic_census.py": frozenset({"GCC"}),
    "scripts/x86_intrinsic_types.py": frozenset({"GCC"}),
    "scripts/operand_constraint_matrix.py": frozenset({"GCC"}),
    "scripts/arithmetic_conversion_matrix.py": frozenset({"GCC"}),
    "scripts/x86_intrinsic_values.py": frozenset({"GCC"}),
}


# ── Workflow walking with execution semantics ──────────────────────────────

# A step `if:` condition that still runs the step on the ordinary
# (green-path) PR run. Anything else — `failure()`, `runner.os == ...`,
# an expression gate — means the step does not execute on the path the
# parity contract is about, so its body is not coverage.
_ACTIVE_IF = {"always()", "${{ always() }}", "success()", "${{ success() }}"}

# The workflow events that exercise the code under review. A workflow
# whose `on:` declares none of them (schedule-only, dispatch-only, a
# release hook, or no `on:` at all — which GitHub refuses to run) never
# executes on the push/pull_request path, so its steps are not coverage
# regardless of what they contain.
#
# POLICY, not GitHub truth: `pull_request_target` (secrets-bearing, runs
# from the BASE ref — a gate there never sees the patch under review) and
# `merge_group` (runs only when branch protection queues a merge, which
# this repository's protection does not require) are deliberately NOT
# coverage events here. Counting them would be the false-green direction
# in both cases: a gate whose only copy lives in a merge_group workflow
# does not run on any push/pull_request path where review happens, and a
# pull_request_target copy arbitrates a different tree than the one the
# contracts pin. If branch protection ever starts requiring checks in
# merge queues, ADD the event here consciously and re-run the whole
# mutation suite — the hosted legs would then need merge-queue coverage
# too, which is a contract change, not a spelling change.
_PR_PATH_EVENTS = frozenset({"push", "pull_request"})

# A reusable workflow is a lane TEMPLATE: the same `run:` bodies execute with
# different inputs, and whether a step runs may depend on one (`if:
# inputs.gate_steps`).  Refusing callers that pass `with:` -- the old policy --
# would have made every sharded lane unverifiable, and "unverifiable" in a
# coverage checker turns into "assumed covered", which is the false-green
# direction.  So inputs are RESOLVED per caller instead: the caller's value
# (or the declared default) is substituted into step conditions and run bodies
# before they are classified.  A condition that still cannot be resolved to a
# boolean is treated as inactive, exactly like any other expression gate.
_INPUT_EXPR = re.compile(r"\$\{\{\s*inputs\.([A-Za-z0-9_-]+)\s*\}\}")


def _input_value(spec: dict | None, supplied: dict) -> object:
    """The value a `workflow_call` input takes for one caller."""
    if spec is None:
        return None
    if "default" in spec:
        return spec["default"]
    if spec.get("required"):
        raise _WorkflowError("required input has no value")
    return None


def _resolve_inputs(document: dict, supplied: dict) -> dict:
    """Resolve `on.workflow_call.inputs` against what the caller passed.

    A `with:` edge onto a workflow that declares NO inputs is refused rather
    than silently ignored: GitHub rejects it ("Invalid input ... is not
    defined in the referenced workflow"), so accepting it here would let the
    walker believe a caller configured a callee when the run would not even
    start. The empty-spec case is the one the recursion tests pin.
    """
    events = document.get("on", document.get(True))
    spec = events.get("workflow_call") if isinstance(events, dict) else None
    if spec is None:
        if supplied:
            raise _WorkflowError(
                "with: supplied to a workflow that declares no workflow_call "
                f"inputs: {sorted(supplied)}")
        return {}
    if not isinstance(spec, dict):
        raise _WorkflowError("malformed workflow_call")
    declared = spec.get("inputs") or {}
    if not isinstance(declared, dict):
        raise _WorkflowError("malformed workflow_call inputs")
    unknown = set(supplied) - set(declared)
    if unknown:
        raise _WorkflowError(f"workflow_call got undeclared inputs: {sorted(unknown)}")
    resolved = {}
    for name, input_spec in declared.items():
        if not isinstance(input_spec, dict):
            raise _WorkflowError(f"malformed workflow_call input: {name}")
        if name in supplied:
            resolved[name] = supplied[name]
        elif "default" in input_spec:
            resolved[name] = input_spec["default"]
        elif input_spec.get("required"):
            raise _WorkflowError(f"required workflow_call input not supplied: {name}")
        else:
            resolved[name] = None
    return resolved


def _truthy(value: object) -> bool:
    if isinstance(value, bool):
        return value
    if value is None:
        return False
    return str(value).strip().lower() in {"true", "1", "yes"}


def _resolve_condition(cond: object, inputs: dict) -> tuple[bool, str]:
    """(runs on the green path, why not) for a step or job `if:`.

    Resolution, in order: absent/`True` -> runs; a literal from _ACTIVE_IF ->
    runs; `inputs.NAME` (optionally negated, optionally with `${{ }}`) ->
    the input's truthiness.  Anything else keeps the old conservative verdict:
    an expression gate is not green-path coverage.
    """
    if cond is None or cond is True:
        return True, ""
    text = str(cond).strip()
    if text in _ACTIVE_IF:
        return True, ""
    match = _INPUT_REF_FULL.match(text)
    if match:
        negated, name = match.group(1), match.group(2)
        if name not in inputs:
            raise _WorkflowError(f"condition references unknown input: {name}")
        value = _truthy(inputs[name])
        if negated:
            value = not value
        if value:
            return True, ""
        return False, f"step `if: {cond}` is false for this caller"
    return False, f"step `if: {cond}` keeps it off the green-path run"


_INPUT_REF_FULL = re.compile(
    r"^\$?\{?\{?\s*(!?)\s*inputs\.([A-Za-z0-9_-]+)\s*\}?\}?$")


def _workflow_triggers(doc: dict) -> set[str]:
    """Event names a workflow's `on:` declares, all spellings.

    `on:` may be a bare event name, a list of names, or a mapping whose
    KEYS are the event names (`on: {pull_request: {branches: [main]}}`).
    PyYAML resolves the unquoted key `on` as the BOOLEAN True (YAML 1.1),
    so the trigger spec lives under `doc[True]` for every workflow written
    the normal way — reading only `doc["on"]` would silently see nothing
    and treat every workflow as trigger-less. Both spellings are read; a
    workflow with neither declares nothing.
    """
    raw = ()
    for key in ("on", True):
        value = doc.get(key)
        if value is None:
            continue
        if isinstance(value, (str, int, bool)):
            raw += (value,)
        elif isinstance(value, (list, dict)):
            raw += tuple(value)
    return {str(event) for event in raw}


def _env_names(env) -> set[str]:
    """Environment variable names declared by one `env:` mapping."""
    names: set[str] = set()
    if isinstance(env, dict):
        names |= {str(k) for k in env}
    elif isinstance(env, list):
        for item in env:
            if isinstance(item, dict):
                names |= {str(k) for k in item}
    return names


def _cut_shell_comment(line: str) -> str:
    """One shell line with its trailing comment removed, QUOTE-AWARE.

    A `#` only starts a comment at a word boundary (POSIX: the # must
    begin a token), never inside single or double quotes, and a backslash
    inside double quotes escapes the next character (inside single quotes
    a backslash is literal). The pre-hardening `re.search(r"\\s#", line)`
    cut at the first ` # ` REGARDLESS of quoting, so a contracted
    invocation carrying a double-quoted argument like "x # y" was
    truncated to an unbalanced-quote line that shlex refuses — and the
    refusal silently DROPPED the invocation from the universal contract
    check (the exact escape hatch this checker exists to keep shut).
    """
    quote: str | None = None
    i = 0
    n = len(line)
    while i < n:
        ch = line[i]
        if quote is not None:
            if ch == "\\" and quote == '"' and i + 1 < n:
                i += 2
                continue
            if ch == quote:
                quote = None
        elif ch in ("'", '"'):
            quote = ch
        elif ch == "#" and (i == 0 or line[i - 1] in " \t"):
            return line[:i].rstrip()
        i += 1
    return line


def _strip_run_comments(run: str) -> str:
    """One `run:` body, comment-stripped, as joined text lines."""
    pieces: list[str] = []
    for line in run.splitlines():
        stripped = line.lstrip()
        if stripped.startswith("#"):
            continue
        pieces.append(_cut_shell_comment(line))
    return "\n".join(pieces)


class _WorkflowError(ValueError):
    """A workflow file this checker refuses to interpret."""


def _unique_keys(loader, node, deep=False):
    """YAML mapping constructor that refuses duplicate keys.

    PyYAML's default loader silently keeps the LAST of two same-named keys,
    so a workflow edit that (accidentally or not) adds a second `run:` to a
    step parses as something other than what a reader sees in the file.
    A checker built on a silently-collapsing parse is a checker that can be
    fed a different file than the one it printed — refuse instead.
    """
    mapping = {}
    for key_node, value_node in node.value:
        key = loader.construct_object(key_node, deep=deep)
        if key in mapping:
            raise _WorkflowError(f"duplicate YAML key {key!r}")
        mapping[key] = loader.construct_object(value_node, deep=deep)
    return mapping


class _MissingDependency(Exception):
    """A third-party module this checker refuses to run without.

    Rendered as a clean, single-message failure — never a traceback —
    because the message is the actionable part (which package, how to
    install it on the system python the mirrors use), and because a
    stack dump buries it.
    """


def _load_workflow(path: Path) -> dict:
    try:
        import yaml
    except ImportError:
        # PyYAML is load-bearing for a REQUIRED gate on both mirrors.
        # It ships with GitHub's runner images, but that is an image
        # property, not a declared dependency — make the absence loud,
        # clean and actionable instead of a ModuleNotFoundError traceback.
        # (pip into a PEP-668 externally-managed system python is the
        # wrong advice on Debian/Ubuntu runners — apt or a venv is right.)
        raise _MissingDependency(
            "PyYAML is required to verify gate parity with execution "
            "semantics. Install it for the python3 the mirrors run "
            "(Debian/Ubuntu: sudo apt-get install -y python3-yaml; "
            "elsewhere: python3 -m pip install pyyaml inside a venv). "
            "Hosted CI installs it explicitly before this gate.")

    class _UniqueKeyLoader(yaml.SafeLoader):
        # A subclass, so the refusing constructor is THIS checker's, never
        # a mutation of the process-global SafeLoader everyone else uses.
        pass

    _UniqueKeyLoader.add_constructor(
        yaml.resolver.BaseResolver.DEFAULT_MAPPING_TAG, _unique_keys)
    try:
        doc = yaml.load(path.read_text(), Loader=_UniqueKeyLoader)
    except _WorkflowError as e:
        raise _WorkflowError(f"{path.name}: {e}") from None
    except yaml.YAMLError as e:
        raise _WorkflowError(f"{path.name}: invalid YAML: {e}") from None
    return doc if isinstance(doc, dict) else {}


@dataclass(frozen=True)
class _RunStep:
    """One hosted `run:` step, with everything a diagnostic needs.

    A diagnostic that says `hosted line 742` points into a synthetic
    concatenation of every workflow's bodies — nobody can open that file.
    Every hosted violation now carries the workflow file, the job id and
    the step name (GitHub's own addressing: click the job, read the step
    log header), plus the line WITHIN that step's body where the offending
    command sits, which a search for the step name reaches immediately.
    """

    path: Path
    job: str
    step: str
    active: bool
    soft: bool
    env_names: frozenset[str]
    body: str
    why: str

    def where(self, lineno: int | None = None) -> str:
        loc = f"{self.path.name} job={self.job} step=\"{self.step}\""
        if lineno is not None:
            loc += f" body-line {lineno}"
        return loc


def _continue_on_error(value) -> bool:
    """Only literal booleans are modeled; Python bool('false') is wrong."""
    if value is None:
        return False
    if type(value) is bool:
        return value
    if isinstance(value, str):
        text = value.strip()
        if text.startswith('${{') and text.endswith('}}'):
            text = text[3:-2].strip()
        if text.lower() in {'true', 'false'}:
            return text.lower() == 'true'
    raise _WorkflowError(f"unsupported continue-on-error expression: {value!r}")


def _job_reachability(jobs: dict) -> dict:
    """Green-path DAG evaluation, including transitive skipped dependencies.

    `always()` overrides skipped needs. Unknown conditions grant no coverage;
    matrix expansion and malformed/recursive dependencies are rejected, not
    approximated as a successful job. This is not a general Actions evaluator.
    """
    states = {}
    ancestor_skips = {}

    def visit(name, stack=()):
        if name in stack:
            raise _WorkflowError(f"recursive job needs: {name}")
        if name not in jobs:
            raise _WorkflowError(f"unknown job dependency: {name}")
        if name in states:
            return states[name]
        job = jobs[name]
        if not isinstance(job, dict):
            raise _WorkflowError(f"malformed job: {name}")
        if 'strategy' in job:
            raise _WorkflowError(f"unsupported job strategy/matrix: {name}")
        needs = job.get('needs', [])
        if isinstance(needs, str):
            needs = [needs]
        if not isinstance(needs, list) or any(not isinstance(n, str) for n in needs):
            raise _WorkflowError(f"malformed job needs: {name}")
        skipped = set()
        for dependency in needs:
            if not visit(dependency, (*stack, name))[0]:
                skipped.add(dependency)
            skipped.update(ancestor_skips[dependency])
        # always() overrides this job's status check; it does not turn an
        # earlier skipped job into a success for downstream default checks.
        # https://docs.github.com/en/actions/how-tos/write-workflows/choose-what-workflows-do/use-jobs#defining-prerequisite-jobs
        ancestor_skips[name] = skipped
        cond = job.get('if')
        active = cond is None or cond is True or str(cond).strip() in _ACTIVE_IF
        why = ''
        if not active:
            why = f"job `if: {cond}` keeps the whole job off the green-path run"
        elif skipped and str(cond).strip() not in {'always()', '${{ always() }}'}:
            active = False
            why = f"skipped job dependencies prevent execution: {', '.join(sorted(skipped))}"
        states[name] = (active, why)
        return states[name]

    for name in jobs:
        visit(name)
    return states


def workflow_run_steps(path: Path):
    """Public walker; recursion state is private, never caller-provided."""
    yield from _workflow_run_steps(path, called=None, inherited_soft=False, stack=(),
                                   inputs={}, caller="")


def _workflow_run_steps(path: Path, *, called, inherited_soft, stack, inputs, caller):
    """Yield one _RunStep record for every `run:` step.

    `active` is False when the WORKFLOW's `on:` triggers never run it on
    the push/pull_request path, or a step- OR JOB-level `if:` keeps the
    step off the green-path run; `soft` is True under step- OR job-level
    `continue-on-error` (the step runs, but its failure cannot fail the
    build — a gate there is not a gate); `env_names` is the union of the
    workflow-, job- and step-level `env:` names the step inherits; `why`
    explains a non-active/non-soft verdict for diagnostics.
    """
    resolved = path.resolve()
    if resolved in stack:
        raise _WorkflowError(f"recursive reusable workflow: {path.name}")
    doc = _load_workflow(path)
    triggers = _workflow_triggers(doc)
    if called is not None and "workflow_call" not in triggers:
        raise _WorkflowError(f"called workflow lacks workflow_call: {path.name}")
    on_pr_path = bool(triggers & _PR_PATH_EVENTS) if called is None else called
    if called is not None:
        events = doc.get('on', doc.get(True))
        spec = events.get('workflow_call') if isinstance(events, dict) else None
        if spec is not None and isinstance(spec, dict) and spec.get("secrets"):
            # Secrets are not inputs: a gate whose activation depends on a
            # secret's presence is not coverage on a fork PR, where secrets are
            # absent, so refusing is still the honest verdict here.
            raise _WorkflowError(f"unsupported reusable secrets: {path.name}")
    # Resolve ALWAYS, not only when called: a workflow that declares
    # `workflow_call` inputs also runs on its own triggers, and its steps
    # reference those inputs. With no caller, the declared defaults are the
    # values -- which is exactly what a standalone `push` run would see.
    inputs = _resolve_inputs(doc, inputs)
    if called is None and triggers == {"workflow_dispatch"}:
        # An opt-in publisher may condition steps on its declared dispatch
        # defaults. Resolve them for parsing, NEVER as PR coverage: the
        # on_pr_path guard below remains false for this entire workflow.
        events = doc.get('on', doc.get(True))
        dispatch = events.get('workflow_dispatch') if isinstance(events, dict) else None
        if isinstance(dispatch, dict):
            declared = dispatch.get('inputs') or {}
            if not isinstance(declared, dict):
                raise _WorkflowError('malformed workflow_dispatch inputs')
            for name, spec in declared.items():
                if not isinstance(spec, dict):
                    raise _WorkflowError(f'malformed workflow_dispatch input: {name}')
                inputs[name] = spec.get('default')
    jobs = doc.get("jobs") or {}
    if not isinstance(jobs, dict):
        raise _WorkflowError(f"malformed jobs mapping: {path.name}")
    reachability = _job_reachability(jobs)
    wf_env = _env_names(doc.get("env"))
    for job_id, job in jobs.items():
        if not isinstance(job, dict):
            continue
        # `steps` is the normal location; composite action files would
        # use `runs.steps`, accepted for future-proofing.
        containers = []
        if isinstance(job.get("steps"), list):
            containers.append(job["steps"])
        runs = job.get("runs") or {}
        if isinstance(runs, dict) and isinstance(runs.get("steps"), list):
            containers.append(runs["steps"])
        job_env = wf_env | _env_names(job.get("env"))
        job_active, job_why = reachability[job_id]
        job_soft = _continue_on_error(job.get("continue-on-error")) or inherited_soft
        # Reachability, not mere presence of workflow_call, grants coverage.
        # Caller conditions and soft-failure policy propagate; workflow env
        # does NOT propagate across reusable workflows in GitHub Actions.
        uses = job.get("uses", "")
        if uses:
            if not isinstance(uses, str) or not uses.startswith("./"):
                raise _WorkflowError(f"unsupported external reusable workflow: {uses}")
            if job.get('secrets'):
                raise _WorkflowError(f"unsupported reusable secrets: {uses}")
            supplied = job.get('with') or {}
            if not isinstance(supplied, dict):
                raise _WorkflowError(f"malformed reusable arguments: {uses}")
            if any(isinstance(value, (dict, list)) for value in supplied.values()):
                raise _WorkflowError(f"structured reusable arguments: {uses}")
            if containers:
                raise _WorkflowError(f"reusable job cannot also contain steps: {job_id}")
            if not re.fullmatch(r"\./\.github/workflows/[^/]+\.ya?ml", uses):
                raise _WorkflowError(f"unsupported local workflow path: {uses}")
            child = path.parent / Path(uses).name
            if not child.is_file() or child.resolve().parent != path.resolve().parent:
                raise _WorkflowError(f"missing/escaping reusable workflow: {uses}")
            yield from _workflow_run_steps(child, called=on_pr_path and job_active,
                                           inherited_soft=job_soft, stack=(*stack, resolved),
                                           inputs=supplied, caller=str(job_id))
        for steps in containers:
            for index, step in enumerate(steps):
                if isinstance(step, dict) and isinstance(step.get("run"), str):
                    cond = step.get("if")
                    active, step_why = _resolve_condition(cond, inputs)
                    soft = _continue_on_error(step.get("continue-on-error"))
                    env = job_env | _env_names(step.get("env"))
                    why = ""
                    if not on_pr_path:
                        names = ", ".join(sorted(triggers)) or "nothing declared"
                        why = (f"workflow `on:' ({names}) never runs on"
                               " the push/pull_request path")
                    elif not job_active:
                        why = job_why
                    elif not active:
                        why = (f"{step_why} (caller {caller})" if caller else step_why)
                    elif job_soft:
                        why = "job-level continue-on-error swallows its red"
                    elif soft:
                        why = "continue-on-error swallows its red"
                    step_name = step.get("name") or step.get("id") \
                        or f"#{index}"
                    yield _RunStep(
                        path=path,
                        job=str(job_id),
                        step=str(step_name),
                        active=active and job_active and on_pr_path,
                        soft=soft or job_soft,
                        env_names=frozenset(env),
                        body=_strip_run_comments(_substitute_inputs(step["run"], inputs)),
                        why=why,
                    )


def _substitute_inputs(body: str, inputs: dict) -> str:
    """Replace `${{ inputs.NAME }}` with the caller's value.

    The bodies are what actually executes, and the invocation grammar matches
    tokens: a body left as `--only "${{ inputs.only }}"` would hide the real
    arguments from every contract. Substitution is textual and total for
    declared inputs; an UNDECLARED reference stays literal, so it fails the
    invocation grammar loudly instead of silently matching nothing.
    """
    def replace(match: re.Match[str]) -> str:
        name = match.group(1)
        if name not in inputs:
            return match.group(0)
        value = inputs[name]
        if isinstance(value, bool):
            return "true" if value else "false"
        return "" if value is None else str(value)

    return _INPUT_EXPR.sub(replace, body)


def run_script_bodies(path: Path) -> str:
    """All ACTIVE `run:` script text of one workflow, comment-stripped.

    Handles the single-line (`run: make check`) and block scalar
    (`run: |`/`run: >`) forms through the YAML parser, so quoting,
    folding, and comment placement cannot fake an execution. Shell
    comment lines and trailing comments inside the script body are
    removed before matching: a gate commented out of its own run block
    executes nothing and must fail parity.

    Execution semantics go one level deeper: a step (or job) whose `if:`
    keeps it off the green-path run, or a WORKFLOW whose `on:` triggers
    never fire on the push/pull_request path (schedule-only,
    dispatch-only, no `on:` at all), does not execute on the PR path, so
    its body is not coverage and is excluded here — a workflow that
    referenced a gate only from a conditional step used to pass parity
    while silently losing coverage. Raises _WorkflowError for files the
    duplicate-key-refusing loader rejects.
    """
    return "\n".join(
        step.body for step in workflow_run_steps(path) if step.active
    )


def allowlist_entries() -> set[str]:
    """Paths named in the orphan allowlist (comments and blanks stripped).

    Each entry is a gate script that is KNOWN to be unwired; the list is a
    reviewed, shrinking record of coverage debt, never a place to park a new
    gate (wiring it into ci_local.sh or a workflow deletes its entry).
    """
    if not ALLOWLIST.exists():
        return set()
    entries = set()
    for line in ALLOWLIST.read_text().splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        # A trailing "  # reason" annotates the entry; only the path
        # matters for matching (a reason can never contain whitespace-free
        # `tests/...sh` shape that would alias another path).
        path = line.split("#", 1)[0].strip()
        if path:
            entries.add(path)
    return entries


def check_orphaned_gates(local_text: str, hosted: str) -> int:
    """Fail on any tests/regression/check_*.sh executed by nothing.

    The parity check above only sees scripts that ci_local.sh already
    references; a gate script wired into NEITHER mirror is invisible to it.
    That blind spot let a whole batch of codegen-contract gates rot
    unexecuted. Every gate script must therefore be referenced by
    ci_local.sh, by a hosted workflow, or be explicitly recorded in the
    allowlist -- and the allowlist must not carry entries that are no
    longer orphans, so it can only shrink.
    """
    if not REGRESSION_DIR.is_dir():
        return 0
    allow = allowlist_entries()
    orphans = []
    for path in sorted(REGRESSION_DIR.glob("check_*.sh")):
        rel = str(path.relative_to(ROOT))
        if rel in local_text or rel in hosted:
            continue
        if rel not in allow:
            orphans.append(rel)
    stale = sorted(p for p in allow if p in local_text or p in hosted)
    ok = True
    if orphans:
        ok = False
        print("gate scripts are wired into nothing and not allowlisted:", file=sys.stderr)
        for p in orphans:
            print(f"  {p}", file=sys.stderr)
        print(
            "  wire the gate into scripts/ci_local.sh and/or a workflow",
            file=sys.stderr,
        )
    if stale:
        ok = False
        print("allowlist entries that are no longer orphans (delete them):", file=sys.stderr)
        for p in stale:
            print(f"  {p}", file=sys.stderr)
    if not ok:
        return 1
    return 0


# ── Contract evaluation ────────────────────────────────────────────────────

def _contract_status(cmd: list[str], option_spec: dict[str, tuple[str, ...]],
                     rest_spec: tuple[str, ...]) -> list[str]:
    """Diff of one command against the option/rest token contract.

    The contract has two layers, because argparse semantics have two
    layers:

    - OPTION/VALUE PAIRS: every option the contract names must appear
      with exactly its expected values (`--as' once with the pinned
      path; `--file' twice with the two corpora — append options carry
      a value LIST, compared as multisets). A duplicate value-taking
      option (argparse `store' runs the LAST occurrence while a
      first-occurrence reader validated the first), an injected value,
      and a value SWAPPED between two pinned options (same flat token
      bag, different pairing: `--objdump <as-path> --as <objdump-path>')
      all fail HERE.
    - REST TOKENS: everything else — flags (`--32', `--offline') and
      positionals — as an exact multiset. An unregistered option
      (`--objcopy /evil'), an extra corpus, a dropped flag, and an
      abbreviated option (`--filt', which argparse would resolve to
      `--filter' while the denylist spelled the full word): all fail
      here.
    """
    actual: dict[str, list[str]] = {}
    rest: Counter = Counter()
    i = 0
    while i < len(cmd):
        tok = cmd[i]
        name, eq, inline = tok.partition("=")
        if not tok.startswith("--"):
            rest[tok] += 1
            i += 1
            continue
        if name not in option_spec or (not eq and (
                i + 1 >= len(cmd) or cmd[i + 1].startswith("--"))):
            # Not a contract option (injected flags/tools land here), or
            # a contract option in a shape the contract does not spell
            # (dangling, or its value looks like a flag).
            rest[tok] += 1
            i += 1
            continue
        value = inline if eq else cmd[i + 1]
        i += 1 if eq else 2
        actual.setdefault(name, []).append(value)
    diff: list[str] = []
    for name in sorted(option_spec):
        want, got = Counter(option_spec[name]), Counter(actual.get(name, []))
        if want != got:
            for tok in sorted((want - got).elements()):
                diff.append(f"missing {name} {tok!r}")
            for tok in sorted((got - want).elements()):
                diff.append(f"unexpected {name} {tok!r}")
    want_rest, got_rest = Counter(rest_spec), rest
    if want_rest != got_rest:
        for tok in sorted((want_rest - got_rest).elements()):
            diff.append(f"missing {tok!r}")
        for tok in sorted((got_rest - want_rest).elements()):
            diff.append(f"unexpected {tok!r}")
    return diff


def _contract_diff(env: list[str], args: list[str],
                   contract: InvocationContract) -> list[str]:
    """Full diff (env prefix + options + rest) of one invocation."""
    diff: list[str] = []
    want_env, got_env = Counter(contract.env_spec), Counter(env)
    if want_env != got_env:
        for tok in sorted((want_env - got_env).elements()):
            diff.append(f"missing env assignment {tok!r}")
        for tok in sorted((got_env - want_env).elements()):
            diff.append(f"unexpected env assignment {tok!r}")
    return diff + _contract_status(args, contract.option_spec,
                                   contract.rest_spec)


def check_invocation_contracts(local_text: str, hosted) -> int:
    """UNIVERSAL invocation parity: every invocation matches a contract.

    For each side (ci_local.sh, hosted run bodies), every command-position
    invocation of a contracted program must conform to exactly one
    registered contract — a second, non-conforming invocation next to a
    conforming one is a failure, because it is precisely the line that
    runs ungated (the old existential check proved *a* conforming line
    exists, which says nothing about the lines around it). A line that
    mentions a contracted program as a token but cannot be resolved to
    command position is an unverifiable mention and fails: gate files
    name these programs to run them, not to discuss them. Every contract
    must also be matched at least once on each declared side — a contract
    nothing satisfies is a gate that no longer exists — and the local
    gate registrations (parsed from comment-stripped `gate NAME fast'
    lines) must carry each contract's name and speed class.

    One rule reaches past the contracted programs: no line of either
    mirror may name a tool of the pinned binutils tree where the shell
    does not expand it (_literal_pin).

    `hosted` is either the joined run-body text (synthetic blobs: the
    mutation tests) or the _RunStep records of the real tree. With
    records, the hosted side is checked STEP BY STEP — every `run:` block
    is its own shell, so a trailing line-continuation at the end of one
    step can never swallow the first line of the next (the joined-text
    form over-joined exactly there), and every diagnostic carries the
    workflow file, job id, step name and body line instead of a line
    number into a synthetic concatenation of all workflows.
    """
    problems: list[str] = []
    # Keyed by contract index: InvocationContract carries a dict (the
    # option spec) and is deliberately not hashable.
    matched = {(i, side): 0 for i, c in enumerate(INVOCATION_CONTRACTS)
               for side in ("local", "hosted") if side in c.sides}
    units: list[tuple[str, str, object]] = [("local", "scripts/ci_local.sh",
                                             local_text)]
    if isinstance(hosted, str):
        units.append(("hosted", "hosted run bodies", hosted))
    else:
        units.extend(("hosted", step, step.body) for step in hosted)

    def _location(side: str, unit: object, cmd: _Cmd) -> str:
        if isinstance(unit, _RunStep):
            return f"{side} {unit.where(cmd.lineno)}"
        where = unit if side == "hosted" else "scripts/ci_local.sh"
        return f"{side} {where} line {cmd.lineno}"

    for side, unit, text in units:
        for cmd in _logical_command_lines(text):
            literal = _literal_pin(cmd)
            if literal is not None:
                problems.append(
                    f"{_location(side, unit, cmd)}: {literal} names a tool "
                    "of the pinned binutils tree behind single quotes or an "
                    "escaped dollar sign; the shell passes that text as it "
                    "stands, and no such path exists — spell the pin in "
                    f"double quotes: {cmd.display()}")
                continue
            for program in GUARDED_PROGRAMS:
                found = _find_invocation(cmd, program)
                if found is None:
                    continue
                if found == "mention":
                    problems.append(
                        f"{_location(side, unit, cmd)}: {program} appears "
                        "outside the command-position grammar — if the line "
                        "runs it, spell it as one command and register it; "
                        "if it is prose, it does not belong in a run body: "
                        f"{cmd.display()}")
                    continue
                quote = found[2].quote_problem()
                if quote is not None:
                    problems.append(
                        f"{_location(side, unit, cmd)}: {program} cannot be "
                        f"verified ({quote}) — if the line runs it, spell it "
                        "as one command and register it; if it is prose, it "
                        f"does not belong in a run body: {cmd.display()}")
                    continue
                env, args = found[0], found[1]
                candidates = [(i, c) for i, c in enumerate(INVOCATION_CONTRACTS)
                              if c.program == program and side in c.sides]
                best: tuple[int, InvocationContract, list[str]] | None = None
                for i, contract in candidates:
                    diff = _contract_diff(env, args, contract)
                    if not diff:
                        matched[(i, side)] += 1
                        best = None
                        break
                    if best is None or len(diff) < len(best[2]):
                        best = (i, contract, diff)
                if best is not None:
                    _i, contract, diff = best
                    problems.append(
                        f"{_location(side, unit, cmd)}: {program} invocation "
                        f"matches no registered contract (nearest: "
                        f"{contract.name}) — " + "; ".join(diff) +
                        f" | invocation: {cmd.display()}")
    for i, contract in enumerate(INVOCATION_CONTRACTS):
        for side in sorted(contract.sides):
            if matched[(i, side)] == 0:
                problems.append(
                    f"{side}: no invocation matches the {contract.name} "
                    f"contract of {contract.program} — the gate is gone; "
                    "restore it (exact invocation in INVOCATION_CONTRACTS)")
    registrations, malformed = gate_registrations(local_text)
    for contract in INVOCATION_CONTRACTS:
        if contract.local_gate is None:
            continue
        name, speed = contract.local_gate
        got = registrations.get(name)
        if got != speed:
            problems.append(
                f'local: gate "{name}" must be registered with speed '
                f'"{speed}" in ci_local.sh (found: {got!r})')
    if malformed:
        for lineno in malformed:
            problems.append(
                f"local line {lineno}: malformed gate registration — "
                '`gate NAME fast|slow\' is the only accepted shape')
    if problems:
        print("invocation contracts violated (every command-position "
              "invocation of a contracted program must match exactly one "
              "registered contract):", file=sys.stderr)
        for item in problems:
            print(f"  {item}", file=sys.stderr)
        return 1
    return 0


# ── Gate registrations, parsed (never substring-matched) ───────────────────

def gate_registrations(text: str) -> tuple[dict[str, str], list[int]]:
    """(`gate NAME fast|slow' registrations, malformed line numbers).

    Parsed from the comment-stripped logical lines — the same grammar the
    runner uses — so a registration named in a comment, a step name, or
    prose can never satisfy a contract, and a `gate NAME <anything else>'
    line is reported as malformed instead of being silently ignored.
    """
    registrations: dict[str, str] = {}
    malformed: list[int] = []
    for cmd in _logical_command_lines(text):
        if cmd.tokens[:1] != ["gate"]:
            continue
        if len(cmd.tokens) >= 3 and cmd.tokens[2] in ("fast", "slow"):
            registrations[cmd.tokens[1]] = cmd.tokens[2]
        else:
            malformed.append(cmd.lineno)
    return registrations, malformed


def check_gate_name_uniqueness(local_text: str) -> int:
    """Every `gate "<name>"` registration must appear exactly once.

    A duplicated registration is not a harmless repeat: it re-runs the whole
    gate, which for the C-compiling gates means recompiling and re-running a
    corpus a second time, and it inflates the PASSED count so a green summary
    overstates how much was actually checked.  Worse, the two copies can drift
    -- one edited, one forgotten -- at which point the summary still says the
    gate passed while the version that was meant to run never did.

    This is the check that was missing when four duplicates shipped: the rest
    of this module reduces gate commands to a `set`, which erases exactly the
    multiplicity a duplicate is made of.  Malformed registrations (a third
    token that is neither fast nor slow) fail too: the runner would treat any
    non-"slow" value as a fast gate, so a typo silently changes the gate's
    --fast behaviour.
    """
    seen: dict[str, list[int]] = {}
    malformed: list[int] = []
    for cmd in _logical_command_lines(local_text):
        if cmd.tokens[:1] != ["gate"]:
            continue
        if len(cmd.tokens) >= 3 and cmd.tokens[2] in ("fast", "slow"):
            seen.setdefault(cmd.tokens[1], []).append(cmd.lineno)
        else:
            malformed.append(cmd.lineno)
    dup_names = sorted(n for n, lines in seen.items() if len(lines) > 1)
    ok = True
    if dup_names:
        ok = False
        print("ci_local.sh registers the same gate name more than once:", file=sys.stderr)
        for name in dup_names:
            print(f"  {name}: registered {len(seen[name])}x at line(s) "
                  f"{', '.join(str(n) for n in seen[name])}", file=sys.stderr)
        print(
            "  a duplicate re-runs the gate and inflates the PASSED count; "
            "keep the registration that sits with its rationale",
            file=sys.stderr,
        )
    if malformed:
        ok = False
        print("malformed gate registrations (`gate NAME fast|slow' is the "
              "only accepted shape):", file=sys.stderr)
        for lineno in malformed:
            print(f"  line {lineno}", file=sys.stderr)
    if not ok:
        return 1

    # Deliberately NOT a multiplicity check over command paths.  The same
    # script under different arguments is a legitimate and common shape here:
    # `check_volatile_destructuring.py` runs as --self-test and then for real,
    # and `asmdiff.py` / `fuzz_diff.py` run once per mode because an i686 gate
    # must not stand in for the missing x64 corpus (see
    # test_ci_gate_parity.py).  COMMAND.findall also matches inside comments,
    # so a path named in prose would count as an invocation.  Requiring unique
    # paths would fail the clean tree; requiring unique gate *names* does not,
    # and catches the actual defect -- a re-registered gate.
    return 0


# ── Execution-semantics guard for contracted programs ──────────────────────

def check_step_guards(paths) -> int:
    """Contracted programs must be real, failing, unperturbed steps.

    Five ways a workflow can display a gate while not running it as one,
    none visible to any text-level parity check:

    - a workflow-level `on:` that never fires on the push/pull_request
      path (schedule-only, dispatch-only, release-only, or no `on:` at
      all): nothing in the file executes on the PR path — the bodies are
      excluded from parity and reported here by name;
    - a step- or job-level `if:` that keeps it off the green-path run
      (the gate 'exists' but executes on no PR path — run_script_bodies
      already excludes these bodies from parity; this reports them by
      name);
    - step- or job-level `continue-on-error: true` (the step runs, but
      its failure cannot fail the build — a gate whose red is invisible
      is not a gate);
    - a workflow/job/step `env:` setting one of the program's hidden
      channels (the argparse-default overrides of the differential
      tools, the provisioner's cache redirects, the suites' pinned-tool
      channels): a hidden env can swap the tool a command line's pins
      never chose;
    - an unverifiable mention of the program in a step body (outside
      the command-position grammar or in quotes hiding a literal path).
    """
    problems: list[str] = []
    for path in paths:
        try:
            steps = list(workflow_run_steps(path))
        except _WorkflowError as e:
            problems.append(f"workflow not parseable under the no-duplicate-"
                            f"keys contract: {e}")
            continue
        for step in steps:
            cmds = _logical_command_lines(step.body)
            present: list[str] = []
            mentions: list[str] = []
            for program in GUARDED_PROGRAMS:
                for cmd in cmds:
                    found = _find_invocation(cmd, program)
                    if isinstance(found, tuple):
                        if found[2].quote_problem() is None:
                            present.append(program)
                        else:
                            mentions.append(program)
                        break
                    if found == "mention":
                        mentions.append(program)
                        break
            if not present and not mentions:
                continue
            label = ", ".join(sorted(set(present) | set(mentions)))
            if not step.active:
                problems.append(
                    f"{step.where()}: {label} sits in a step kept off the "
                    f"green-path run ({step.why}) — a gate that does not "
                    "execute on the PR path is not coverage")
            if step.soft:
                problems.append(
                    f"{step.where()}: {label} runs under continue-on-error "
                    f"({step.why}) — a gate whose failure cannot fail the "
                    "build is not a gate")
            for program in sorted(set(present)):
                hit = sorted(PROGRAM_ENV_CHANNELS.get(program, frozenset())
                             & step.env_names)
                if hit:
                    problems.append(
                        f"{step.where()}: {program} runs with hidden env "
                        f"{hit} — a channel that can override what the "
                        "invocation's own pins chose")
            for program in sorted(set(mentions) - set(present)):
                problems.append(
                    f"{step.where()}: {program} is mentioned in a run body "
                    "outside the command-position grammar — spell it as one "
                    "command or remove the mention")
    if problems:
        print("gate steps violate execution semantics:", file=sys.stderr)
        for item in problems:
            print(f"  {item}", file=sys.stderr)
        return 1
    return 0


HOSTED_ONLY = ROOT / "scripts" / "ci_hosted_only.txt"
CARGO_SUBCOMMAND = re.compile(r"\bcargo\s+(?:\+\S+\s+)?([a-z][a-z-]*)")
CARGO_CONFIG = re.compile(r"""--config[\s=]+(['"]?)([A-Za-z0-9_.-]+=[^'"\s]+)\1""")


def check_hosted_steps_mirrored(local_text: str, hosted: str) -> int:
    """The reverse direction: everything hosted CI executes runs locally too.

    main() proves every ci_local gate is also hosted; nothing proved the
    converse, so a step added to a workflow alone (PR #639's two
    debug-assertions steps, the inline-asm UTF-8 check) left ci_local
    green on a tree CI could fail.  Checked: every gate/helper script a
    workflow executes, every cargo subcommand, and every `--config` build
    mode (a different profile is a different compiler: debug-assertions
    compile in the %rax shadow-epoch validator).  Exceptions live in
    ci_hosted_only.txt with a reason; like the orphan allowlist it can only
    shrink -- an entry that ci_local now mirrors must be deleted.
    """
    # Execution semantics on the local side too: a ci_local comment that
    # names a script or a build mode runs nothing. Same quote-aware
    # cutting as the hosted side (a " # " inside a quoted argument is
    # data, not a comment).
    kept = []
    for line in local_text.splitlines():
        if line.lstrip().startswith("#"):
            continue
        kept.append(_cut_shell_comment(line))
    local_text = "\n".join(kept)
    allow = set()
    if HOSTED_ONLY.exists():
        for line in HOSTED_ONLY.read_text().splitlines():
            entry = line.split("#", 1)[0].strip()
            if entry:
                allow.add(entry)
    missing = []
    for path in sorted(set(COMMAND.findall(hosted))):
        if path not in local_text and path not in allow:
            missing.append(f"script {path}")
    local_subs = set(CARGO_SUBCOMMAND.findall(local_text))
    for sub in sorted(set(CARGO_SUBCOMMAND.findall(hosted))):
        if sub not in local_subs and f"cargo {sub}" not in allow:
            missing.append(f"cargo {sub}")
    local_cfg = {m[1] for m in CARGO_CONFIG.findall(local_text)}
    for cfg in sorted({m[1] for m in CARGO_CONFIG.findall(hosted)}):
        if cfg not in local_cfg and f"--config {cfg}" not in allow:
            missing.append(f"--config {cfg}")
    stale = sorted(
        e
        for e in allow
        if e in local_text
        or (e.startswith("cargo ") and e[6:] in local_subs)
        or (e.startswith("--config ") and e[9:] in local_cfg)
    )
    if missing:
        print("ci_local.sh does not mirror these hosted CI steps:", file=sys.stderr)
        for item in missing:
            print(f"  {item}", file=sys.stderr)
        print(
            "  mirror them in scripts/ci_local.sh (or, for a measurement that has"
            " no local meaning, record it with a reason in"
            " scripts/ci_hosted_only.txt)",
            file=sys.stderr,
        )
    if stale:
        print("ci_hosted_only.txt entries ci_local.sh now mirrors (delete them):", file=sys.stderr)
        for item in stale:
            print(f"  {item}", file=sys.stderr)
    return 1 if missing or stale else 0


# Corpus metadata: discovery must cover future test modules, not one pinned file.
FUZZ_TEST_COMMAND = ("python3", "-m", "unittest", "discover", "-s", "tests/fuzz", "-p", "test_*.py")


def check_fuzz_test_gate_parity(local_text: str, hosted: str) -> int:
    """Require executable discovery in both mirrors, and a FAST local gate."""
    for where, text, wanted in (
        ("local", local_text, ("gate", "fuzz-harness-tests", "fast", *FUZZ_TEST_COMMAND)),
        ("hosted", hosted, FUZZ_TEST_COMMAND),
    ):
        commands = []
        for line in text.replace("\\\n", " ").splitlines():
            try:
                commands.append(tuple(shlex.split(line, comments=True)))
            except ValueError:
                continue
        if wanted not in commands:
            print(f"missing {where} fuzz-harness discovery gate", file=sys.stderr)
            return 1
    return 0


def main() -> int:
    local_text = LOCAL.read_text()
    failures: list[str] = []
    if check_gate_name_uniqueness(local_text) != 0:
        failures.append("gate name uniqueness")
    local_paths = set(COMMAND.findall(local_text)) - sourced_libraries()
    workflows = sorted(WORKFLOWS.glob("*.yml"))
    try:
        # One walk, both consumers: the structured records drive the
        # invocation-contract check (per-step bodies, real diagnostics);
        # the substring layers (presence, orphans, hosted-mirrored, fuzz
        # discovery) take the joined active text, as before.
        records = {path: list(workflow_run_steps(path))
                   for path in workflows}
    except _WorkflowError as e:
        print(f"error: {e}", file=sys.stderr)
        return 1
    except _MissingDependency as e:
        print(f"error: {e}", file=sys.stderr)
        return 1
    active_steps = [step for steps in records.values() for step in steps
                    if step.active]
    hosted = "\n".join(step.body for step in active_steps)
    missing = sorted(path for path in local_paths if path not in hosted)
    if missing:
        print("hosted CI is missing standalone ci_local gates:", file=sys.stderr)
        for path in missing:
            print(f"  {path}", file=sys.stderr)
        failures.append("hosted gate presence")
    checks = (
        ("orphaned gate scripts", check_orphaned_gates(local_text, hosted)),
        ("fuzz harness discovery", check_fuzz_test_gate_parity(local_text, hosted)),
        ("invocation contracts",
         check_invocation_contracts(local_text, active_steps)),
        ("workflow step guards", check_step_guards(workflows)),
        ("hosted steps mirrored", check_hosted_steps_mirrored(local_text, hosted)),
    )
    for name, rc in checks:
        if rc != 0:
            failures.append(name)
    if failures:
        # Every check has already printed its own diagnostics above; run
        # them ALL (not first-fail) so one run reports every violation.
        print("ci gate parity: FAILED (" + "; ".join(failures) + ")", file=sys.stderr)
        return 1
    print(
        f"CI/local standalone gate parity: PASS ({len(local_paths)} commands, "
        f"{len(INVOCATION_CONTRACTS)} registered invocation contracts, "
        "2 mode/corpus-specific asm-diff gates, encdiff corpus gate, "
        "contract suites wired to the pinned pair, step semantics guarded, "
        "strict full linker suite, hosted steps mirrored)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
