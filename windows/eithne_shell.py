#!/usr/bin/env python3
"""
Eithne - a personalized command-line shell for Windows (Python version).

Assignment rule: every command must end with "-eithne"
(e.g. ls-eithne, pwd-eithne, mkdir-eithne). Commands with a wrong or
missing suffix are rejected and never executed.

Usage:
    py eithne_shell.py            interactive shell
    py eithne_shell.py demo.txt   mini-scripting: run commands from a file

Features: built-ins (ls/pwd/mkdir/cat/cd/echo/clear/help/history/jobs/exit),
external commands, pipes (|), redirection (> >> <), background (&),
history, and script files. See README.md at the repo root.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import threading
from pathlib import Path

SUFFIX = "-eithne"
OPERATORS = "|><&"


class ShellError(Exception):
    """User-facing error (bad syntax, bad suffix, missing file...)."""


# ---------------------------------------------------------------------------
# Lexer / parser
# ---------------------------------------------------------------------------

def tokenize(line: str) -> list[tuple[str, str]]:
    """Split a line into (kind, text) tokens.

    Kinds: WORD, PIPE, GT, GTGT, LT, AMP. Quotes are honoured:
    "my file.txt" stays one WORD, and operators inside quotes are literal.
    Operators may be attached to words: `>out.txt`, `a-eithne|b-eithne`.
    """
    tokens: list[tuple[str, str]] = []
    i, n = 0, len(line)
    while i < n:
        ch = line[i]
        if ch.isspace():
            i += 1
        elif ch == "|":
            tokens.append(("PIPE", ch)); i += 1
        elif ch == ">":
            if line.startswith(">>", i):
                tokens.append(("GTGT", ">>")); i += 2
            else:
                tokens.append(("GT", ch)); i += 1
        elif ch == "<":
            tokens.append(("LT", ch)); i += 1
        elif ch == "&":
            tokens.append(("AMP", ch)); i += 1
        else:
            word = ""
            while i < n and not line[i].isspace() and line[i] not in OPERATORS:
                if line[i] in "\"'":
                    quote = line[i]; i += 1
                    start = i
                    while i < n and line[i] != quote:
                        # \" inside double quotes is a literal quote.
                        if quote == '"' and line[i] == "\\" and i + 1 < n and line[i + 1] == '"':
                            word += line[start:i] + '"'
                            i += 2; start = i
                        else:
                            i += 1
                    if i >= n:
                        raise ShellError("unterminated quote")
                    word += line[start:i]; i += 1  # skip closing quote
                else:
                    word += line[i]; i += 1
            tokens.append(("WORD", word))
    return tokens


def strip_suffix(word: str) -> str:
    """Turn 'ls-eithne' into 'ls'; raise ShellError if the suffix is wrong."""
    if len(word) > len(SUFFIX) and word.lower().endswith(SUFFIX):
        base = word[: -len(SUFFIX)]
        if base and not base.endswith("-"):
            return base
    raise ShellError(
        f"'{word}' rejected: every command must end in '{SUFFIX}' "
        f"(try '{word.split('-')[0]}{SUFFIX}')"
    )


def parse(line: str) -> tuple[list[list[str]], str | None, str | None, bool, bool]:
    """Parse + validate a line.

    Returns (stages, input_file, output_file, append, background) where each
    stage is a token list whose command already has the suffix stripped.
    Validation of ALL stages happens here, before anything is executed.
    """
    tokens = tokenize(line)
    stages: list[list[str]] = []
    current: list[str] = []
    input_file = output_file = None
    append = background = False
    redirect_for = None  # "in" | "out" | "append" — next WORD is its filename

    for kind, text in tokens:
        if redirect_for:
            if kind != "WORD":
                raise ShellError(f"expected a filename after the redirection operator")
            if redirect_for == "in":
                input_file = text
            elif redirect_for == "out":
                output_file, append = text, False
            else:
                output_file, append = text, True
            redirect_for = None
        elif kind == "PIPE":
            stages.append(current); current = []
        elif kind == "GT":
            redirect_for = "out"
        elif kind == "GTGT":
            redirect_for = "append"
        elif kind == "LT":
            redirect_for = "in"
        elif kind == "AMP":
            if background:
                raise ShellError("'&' may only appear once, at the end of the line")
            background = True
        else:  # WORD
            if background:
                raise ShellError("'&' (background) must be at the end of the line")
            current.append(text)

    if redirect_for:
        raise ShellError("expected a filename after the redirection operator")
    stages.append(current)

    stripped: list[list[str]] = []
    for stage in stages:
        if not stage:
            raise ShellError("empty command in pipeline")
        stripped.append([strip_suffix(stage[0])] + stage[1:])
    return stripped, input_file, output_file, append, background


# ---------------------------------------------------------------------------
# Built-in commands (implemented here so they work identically everywhere)
# Each returns (output_text, exit_code).
# ---------------------------------------------------------------------------

HELP_TEXT = f"""\
Eithne shell — every command must end with '{SUFFIX}'.

Built-ins:
  ls{SUFFIX} [-a] [-l] [dir]     list directory contents
  pwd{SUFFIX}                     print working directory
  mkdir{SUFFIX} [-p] <dir>...     create directories
  cat{SUFFIX} <file>...           print file contents (or piped input)
  cd{SUFFIX} [dir]                change directory
  echo{SUFFIX} <text...>          print text
  clear{SUFFIX}                   clear the screen
  history{SUFFIX}                 show command history
  jobs{SUFFIX}                    show background jobs
  help{SUFFIX}                    this help
  exit{SUFFIX}                    leave the shell

Operators:  | pipe   > collect output to file   >> append   < read from file   & background
Examples:   ls{SUFFIX} | cat{SUFFIX}      echo{SUFFIX} hi > out.txt      ping{SUFFIX} 127.0.0.1 &
Any other program works too, with the suffix: notepad{SUFFIX} file.txt
"""


class Shell:
    def __init__(self) -> None:
        self.history: list[str] = []
        self.jobs: list[dict] = []

    # --- built-ins ---------------------------------------------------------

    def builtin_ls(self, args, data):
        show_all, long_fmt, path = False, False, "."
        for a in args:
            if a.startswith("-") and len(a) > 1 and all(c in "al" for c in a[1:]):
                show_all |= "a" in a; long_fmt |= "l" in a
            else:
                path = a
        p = Path(path)
        if not p.exists():
            return f"ls{SUFFIX}: {path}: no such file or directory\n", 1
        if p.is_file():
            return f"{path}\n", 0
        lines = []
        for entry in sorted(p.iterdir(), key=lambda e: e.name.lower()):
            if not show_all and entry.name.startswith("."):
                continue
            if long_fmt:
                try:
                    size = entry.stat().st_size
                except OSError:
                    size = 0
                lines.append(f"{'d' if entry.is_dir() else '-'} {size:>10}  {entry.name}")
            else:
                lines.append(entry.name + ("/" if entry.is_dir() else ""))
        return "".join(x + "\n" for x in lines), 0

    def builtin_pwd(self, args, data):
        return str(Path.cwd()) + "\n", 0

    def builtin_mkdir(self, args, data):
        parents, dirs = False, []
        for a in args:
            if a == "-p":
                parents = True
            else:
                dirs.append(a)
        if not dirs:
            return f"mkdir{SUFFIX}: missing operand\n", 1
        out, code = "", 0
        for d in dirs:
            try:
                Path(d).mkdir(parents=parents)
            except FileExistsError:
                out += f"mkdir{SUFFIX}: {d}: already exists\n"; code = 1
            except OSError as e:
                out += f"mkdir{SUFFIX}: {d}: {e.strerror}\n"; code = 1
        return out, code

    def builtin_cat(self, args, data):
        if not args:
            return (data or ""), 0
        out, code = "", 0
        for name in args:
            try:
                out += Path(name).read_text(encoding="utf-8", errors="replace")
            except OSError as e:
                out += f"cat{SUFFIX}: {name}: {e.strerror}\n"; code = 1
        return out, code

    def builtin_cd(self, args, data):
        target = args[0] if args else str(Path.home())
        try:
            os.chdir(os.path.expanduser(target))
        except OSError as e:
            return f"cd{SUFFIX}: {target}: {e.strerror}\n", 1
        return "", 0

    def builtin_echo(self, args, data):
        newline = True
        if args and args[0] == "-n":
            args, newline = args[1:], False
        return " ".join(args) + ("\n" if newline else ""), 0

    def builtin_clear(self, args, data):
        return "\033[2J\033[3J\033[H", 0

    def builtin_history(self, args, data):
        return "".join(f"{i:>4}  {line}\n" for i, line in enumerate(self.history, 1)), 0

    def builtin_jobs(self, args, data):
        self._reap_jobs()
        if not self.jobs:
            return "(no background jobs)\n", 0
        lines = []
        for job in self.jobs:
            proc = job.get("proc")
            label = f"[{proc.pid}]" if proc is not None else "[thread]"
            lines.append(f"{label} {job['cmdline']}\n")
        return "".join(lines), 0

    def builtin_help(self, args, data):
        return HELP_TEXT, 0

    BUILTINS = {
        "ls": "builtin_ls", "pwd": "builtin_pwd", "mkdir": "builtin_mkdir",
        "cat": "builtin_cat", "cd": "builtin_cd", "echo": "builtin_echo",
        "clear": "builtin_clear", "history": "builtin_history",
        "jobs": "builtin_jobs", "help": "builtin_help",
    }

    def is_builtin(self, base: str) -> bool:
        return base in self.BUILTINS

    def run_builtin(self, base: str, args, data):
        return getattr(self, self.BUILTINS[base])(args, data)

    # --- execution ---------------------------------------------------------

    def _reap_jobs(self) -> None:
        still = []
        for job in self.jobs:
            proc = job.get("proc")
            if proc is not None:
                rc = proc.poll()
                if rc is None:
                    still.append(job)
                else:
                    print(f"[done] {job['cmdline']} (exit code {rc})")
            elif job["thread"].is_alive():
                still.append(job)
        self.jobs = still

    @staticmethod
    def _resolve(base: str) -> str | None:
        return shutil.which(base)  # honours PATHEXT (.exe/.cmd/.bat) on Windows

    @staticmethod
    def _external_argv(resolved: str, args) -> list[str]:
        if resolved.lower().endswith((".bat", ".cmd")):
            return [os.environ.get("COMSPEC", "cmd.exe"), "/c", resolved, *args]
        return [resolved, *args]

    def _read_input(self, input_file):
        if input_file is None:
            return None
        try:
            return Path(input_file).read_text(encoding="utf-8", errors="replace")
        except OSError as e:
            raise ShellError(f"{input_file}: {e.strerror}")

    def _emit(self, text, output_file, append):
        if output_file is None:
            sys.stdout.write(text)
        else:
            mode = "a" if append else "w"
            with open(output_file, mode, encoding="utf-8") as fh:
                fh.write(text)

    def _run_pipeline(self, stages, data, output_file, append):
        """Run a pipeline in the foreground; returns the last exit code."""
        code = 0
        for base, *args in stages:
            if self.is_builtin(base):
                out, code = self.run_builtin(base, args, data)
                data = out
            elif base == "exit":
                raise ShellError(f"'exit{SUFFIX}' can only be used on its own")
            else:
                resolved = self._resolve(base)
                if resolved is None:
                    print(f"eithne: '{base}{SUFFIX}': unknown command", file=sys.stderr)
                    code, data = 127, ""
                    continue
                captured = subprocess.run(
                    self._external_argv(resolved, args),
                    input=(data.encode("utf-8") if data is not None else None),
                    stdout=subprocess.PIPE,
                )
                code = captured.returncode
                data = captured.stdout.decode("utf-8", errors="replace")
        self._emit(data or "", output_file, append)
        return code

    def execute_line(self, line: str) -> bool:
        """Execute one line. Returns False only when the shell should exit."""
        line = line.strip()
        if not line or line.startswith("#"):
            return True
        self.history.append(line)
        self._reap_jobs()
        try:
            stages, in_file, out_file, append, background = parse(line)
        except ShellError as e:
            print(f"eithne: {e}", file=sys.stderr)
            return True

        # exit: only meaningful as a single command with no redirection.
        if len(stages) == 1 and stages[0][0] == "exit":
            return False

        try:
            data = self._read_input(in_file)

            if background:
                return self._run_background(stages, data, out_file, append, line)

            # Single built-in (or single external with inherited console):
            # run directly so `cd` persists and interactive programs work.
            if len(stages) == 1 and self.is_builtin(stages[0][0]):
                base, args = stages[0][0], stages[0][1:]
                out, _code = self.run_builtin(base, args, data)
                self._emit(out, out_file, append)
                return True
            if len(stages) == 1:
                base, args = stages[0][0], stages[0][1:]
                resolved = self._resolve(base)
                if resolved is None:
                    print(f"eithne: '{base}{SUFFIX}': unknown command", file=sys.stderr)
                    return True
                if data is None and out_file is None:
                    subprocess.run(self._external_argv(resolved, args))
                else:
                    self._run_pipeline(stages, data, out_file, append)
                return True

            self._run_pipeline(stages, data, out_file, append)
            return True
        except ShellError as e:
            print(f"eithne: {e}", file=sys.stderr)
            return True
        except OSError as e:  # e.g. output file cannot be created
            print(f"eithne: {e}", file=sys.stderr)
            return True
        except KeyboardInterrupt:
            print()
            return True

    def _run_background(self, stages, data, out_file, append, line) -> bool:
        if len(stages) == 1 and not self.is_builtin(stages[0][0]) and stages[0][0] != "exit":
            base, args = stages[0][0], stages[0][1:]
            resolved = self._resolve(base)
            if resolved is None:
                print(f"eithne: '{base}{SUFFIX}': unknown command", file=sys.stderr)
                return True
            out_fh = (open(out_file, "a" if append else "w", encoding="utf-8")
                      if out_file else None)
            try:
                proc = subprocess.Popen(
                    self._external_argv(resolved, args),
                    stdin=subprocess.PIPE if data is not None else None,
                    stdout=out_fh if out_fh else None,
                    stderr=out_fh if out_fh else None,
                )
                if data is not None:
                    proc.stdin.write(data.encode("utf-8"))
                    proc.stdin.close()
            finally:
                if out_fh:
                    out_fh.close()
            self.jobs.append({"proc": proc, "cmdline": line})
            print(f"[background] pid {proc.pid}: {line}")
            return True

        # Built-ins / pipelines in the background: run on a thread.
        def target():
            try:
                self._run_pipeline_capture(stages, data)
            except Exception:
                pass

        thread = threading.Thread(target=target, daemon=True)
        thread.start()
        self.jobs.append({"proc": None, "thread": thread, "cmdline": line})
        print(f"[background] {line}")
        return True

    def _run_pipeline_capture(self, stages, data) -> None:
        """Pipeline variant for background threads: output is discarded
        unless redirected; errors are swallowed (job is fire-and-forget)."""
        for base, *args in stages:
            if self.is_builtin(base):
                out, _ = self.run_builtin(base, args, data)
                data = out
            else:
                resolved = self._resolve(base)
                if resolved is None:
                    return
                done = subprocess.run(
                    self._external_argv(resolved, args),
                    input=(data.encode("utf-8") if data is not None else None),
                    stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                )
                data = done.stdout.decode("utf-8", errors="replace")

    # --- drivers -----------------------------------------------------------

    def repl(self) -> int:
        print(f"""eithne
every command ends in {SUFFIX}:
  ls{SUFFIX}  pwd{SUFFIX}  mkdir{SUFFIX} <name>  cat{SUFFIX} <file>
  cd{SUFFIX} <dir>  echo{SUFFIX} <text>  clear{SUFFIX}
  history{SUFFIX}  jobs{SUFFIX}  help{SUFFIX}  exit{SUFFIX}
type help{SUFFIX} for the full list""")
        while True:
            self._reap_jobs()
            try:
                line = input(f"eithne:{os.getcwd()}> ")
            except EOFError:
                print()
                return 0
            except KeyboardInterrupt:
                print()
                continue
            if not self.execute_line(line):
                return 0

    def run_script(self, path: str) -> int:
        try:
            lines = Path(path).read_text(encoding="utf-8", errors="replace").splitlines()
        except OSError as e:
            print(f"eithne: cannot read script '{path}': {e.strerror}", file=sys.stderr)
            return 2
        for raw in lines:
            stripped = raw.strip()
            if not stripped or stripped.startswith("#"):
                continue
            print(f"eithne:{os.getcwd()}> {stripped}")
            if not self.execute_line(stripped):
                break
        return 0


def _set_console_title() -> None:
    """Name the window 'eithne' instead of the python/py.exe path.

    Inside Eithne this also fixes the GUI window title, which mirrors the
    shell's console title. Best-effort only: failures are ignored.
    """
    try:
        import ctypes

        ctypes.windll.kernel32.SetConsoleTitleW("eithne")
    except Exception:
        pass
    if sys.stdout.isatty():
        sys.stdout.write("\033]0;eithne\007")
        sys.stdout.flush()


def main(argv: list[str]) -> int:
    _set_console_title()
    try:  # Windows consoles may default to a legacy code page.
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")
        sys.stderr.reconfigure(encoding="utf-8", errors="replace")
    except (AttributeError, ValueError):
        pass
    shell = Shell()
    if len(argv) > 1 and argv[1] in ("-h", "--help"):
        print(__doc__)
        return 0
    if len(argv) > 1:
        return shell.run_script(argv[1])
    return shell.repl()


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
