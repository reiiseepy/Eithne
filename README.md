# Eithne — Personalized Command-Line Shell (Semestrial Project)

A custom shell built for the assignment: **every command must end with the
name suffix `-eithne`**. Commands with a wrong or missing suffix are rejected
and never executed; unknown commands are reported as errors. Only valid,
suffixed commands run.

Two implementations of the same shell are provided, one per operating system:

| Version | Language | Runs on | Process model |
|---|---|---|---|
| `windows/eithne_shell.py` | **Python 3** (`subprocess`) | Windows | `subprocess.Popen` / `run` |
| `linux/src/*.cpp` | **C++17** | Linux (Ubuntu) | `fork()` + `execvp()`, `pipe()`, `dup2()` |

The Windows Python shell also runs **inside the Eithne GUI terminal**
(`src/` — a Rust/ConPTY terminal emulator): Eithne starts it in its
pseudo-console instead of PowerShell. See [Running inside Eithne](#running-inside-eithne-windows).

## Which OS runs this better: Ubuntu or Windows?

Technically **Ubuntu/Linux** — this kind of assignment (pipes, redirection,
background jobs, `fork`/`execvp`) is native there, and the spec's basic
commands (`ls`, `pwd`, `mkdir`, `cat`) all exist. On Windows, `cmd.exe` has
none of `ls/pwd/mkdir/cat` (PowerShell only aliases some of them), and there
is no `fork()`, so the Windows version implements the basics as built-ins
and drives processes through `subprocess`.

That is exactly why the code is split the way it is: the *shell logic*
(parser, suffix rule, built-ins) is identical in both versions, and only the
*process execution layer* differs per OS. Both versions were tested:
Python 3.14 on Windows, and g++ 15 on Ubuntu (via WSL2).

## Repository map

```
src/                     Eithne GUI terminal (Rust) — spawns the shell via ConPTY
windows/
  eithne_shell.py        Windows shell (Python) — the whole shell in one file
  demo.txt               demo script (mini-scripting example)
linux/
  Makefile
  demo.txt               same demo script for Linux
  src/
    main.cpp             REPL loop, prompt, script-file mode
    parser.h/.cpp        lexer + parser + '-eithne' suffix validation
    builtins.h/.cpp      ls/pwd/mkdir/cat/cd/echo/clear/history/jobs/help/exit
    executor.h/.cpp      fork/execvp, pipes, redirection, background jobs (waitpid)
README.md                this file
```

## How to run

### Windows (Python)

Requires Python 3 (`py` launcher). **Note:** a `python.exe` that only opens
the Microsoft Store is the placeholder stub — use `py` instead:

```bat
py windows\eithne_shell.py                  :: interactive shell
py windows\eithne_shell.py windows\demo.txt :: run the demo script
```

### Portable single exe (recommended)

Copy **just `eithne.exe`** (`target\debug\eithne.exe`, or a release build) to
any Windows 10 (1809+) / 11 PC and run it — no Python install and no loose
script files needed. The personalized shell is built into the exe itself
(native Rust, launched internally as `eithne.exe --eithne-shell`), so the
GUI, tabs and shell all work from that one file. The standalone Python shell
below remains available for coursework / running in any terminal.

### Running inside Eithne (Windows)

```bat
cargo run
```

Eithne's ConPTY launcher (`default_shell()` in `src/pty.rs`) picks the shell
in this order:

1. `$EITHNE_SHELL` environment variable, if set (a full command line, e.g. `pwsh.exe`);
2. the built-in shell — this same exe re-executed with `--eithne-shell`
   (native Rust in `src/shell.rs`), which is what makes the exe portable;
3. the Python shell — `py.exe -u windows\eithne_shell.py` — if found next to
   the Eithne executable or in the repo layout (development fallback);
4. `pwsh.exe`, else `powershell.exe`, else `cmd.exe`.

So in the Eithne window you get the personalized shell directly. (Leaving it
with `exit-eithne` closes the Eithne window too, because its shell process ended.)

### Ubuntu / Linux (C++)

```bash
sudo apt install g++ make        # compiler + build tool (once)
cd linux
make                             # or: g++ -std=c++17 -Wall -Wextra -O2 -o eithne-shell src/*.cpp
./eithne-shell                   # interactive shell
./eithne-shell demo.txt          # run the demo script
```

## Commands

Every command ends in `-eithne`. Built-ins are implemented inside the shell
itself (so they work identically on both OSes and `cd-eithne` persists);
anything else is treated as an external program whose name you suffix.

| Command | Meaning |
|---|---|
| `ls-eithne [-a] [-l] [dir]` | list directory contents |
| `pwd-eithne` | print working directory |
| `mkdir-eithne [-p] <dir>...` | create directories |
| `cat-eithne <file>...` | print file contents (or piped/redirected input) |
| `cd-eithne [dir]` | change directory (no arg = home) |
| `echo-eithne <text...>` | print text |
| `clear-eithne` | clear the screen |
| `history-eithne` | show command history |
| `jobs-eithne` | show background jobs |
| `help-eithne` | show help |
| `exit-eithne` | leave the shell |
| `<program>-eithne <args>` | any external program, e.g. `ping-eithne 127.0.0.1`, `notepad-eithne notes.txt` (Windows), `grep-eithne foo file.txt` (Linux) |

### Valid vs. invalid examples

```
ls-eithne                       ✅ valid     -> lists the current directory
mkdir-eithne demo               ✅ valid     -> creates demo/
cat-eithne notes.txt | cat-eithne   ✅ valid -> prints the file through a pipe
ls                              ❌ rejected  -> 'ls' rejected: every command must end in '-eithne'
ls-omar                         ❌ rejected  -> wrong suffix
ls-eithne2                      ❌ rejected  -> suffix is not at the end
pwd-eithne | ls                 ❌ rejected  -> the whole line is rejected before anything runs
foobar-eithne                   ❌ rejected  -> unknown command
```

## Optional features implemented

- **Pipes (`|`)** — output of one command feeds the next; *every* segment
  must carry the suffix. E.g. `ls-eithne | head-eithne -3` (Linux),
  `cat-eithne greeting.txt | cat-eithne` (both).
- **I/O redirection (`>`, `>>`, `<`)** — `echo-eithne hi > out.txt` writes to a
  file, `>>` appends, `cat-eithne < out.txt` reads from a file.
- **Background execution (`&`)** — `sleep-eithne 30 &` (Linux) /
  `ping-eithne 127.0.0.1 &` (Windows) returns the prompt immediately;
  `jobs-eithne` lists running jobs and a `[done]` notice appears when one finishes.
- **Built-in commands** — `cd`, `history`, `help` (plus `echo`, `clear`, `jobs`, `exit`), all suffixed.
- **Mini scripting** — pass a file of commands: `py windows\eithne_shell.py demo.txt`
  or `./eithne-shell demo.txt`. Blank lines and `#` comments are skipped, and
  each executed line is echoed with the prompt, which makes it handy for demos.

## How it works

### 1. REPL loop

Both versions run the same loop: print a prompt containing the current
directory (`eithne:C:\path>`), read a line, execute it, repeat — until
`exit-eithne` or end-of-file. Errors never kill the loop; they are printed
with an `eithne:` prefix and the next prompt appears.

### 2. Lexer + parser

Each line is tokenized honouring quotes (`"my file.txt"` is one argument,
operators inside quotes are literal) and recognizing the operators
`|`, `>`, `>>`, `<`, `&` — even when attached to words (`>out.txt`,
`ls-eithne|cat-eithne`). The parser groups tokens into pipeline stages plus
the whole-line redirection/background flags.

### 3. Suffix validation (before anything runs)

The parser strips `-eithne` from the command word of **every** stage and
fails the whole line if any stage is wrong, carries the wrong name, or is
empty. Because validation happens before execution, a line like
`pwd-eithne | ls` runs *nothing* — not even the valid first command.
A suffixed but unknown program (`foobar-eithne`) passes validation and is
then reported as an unknown command at execution time.

### 4. Built-ins vs. external commands

`ls/pwd/mkdir/cat/cd/echo/clear/history/jobs/help/exit` are built-ins,
implemented by the shell itself. This is essential on Windows (where those
Unix commands don't exist in `cmd.exe`) and makes `cd-eithne` affect
subsequent commands, which an external program could never do. Everything
else is external: the suffix is stripped and the real program is looked up
and run (`ping-eithne` → `ping`).

### 5. Execution — Windows (Python)

- External commands are resolved with `shutil.which` (honours `PATHEXT`, so
  `.exe/.cmd/.bat` all work; batch files are launched through `cmd /c`) and
  run with `subprocess`. A lone external command inherits the console, so
  interactive programs (e.g. `notepad-eithne`) behave normally.
- In a pipeline, each stage's captured stdout becomes the next stage's
  stdin — this works uniformly for built-ins and external programs.
- `&` starts the command with `subprocess.Popen` (external) or on a thread
  (built-ins/pipelines) and records it as a job; finished jobs are reaped
  and reported (`[done] ...`) at the next prompt.

### 6. Execution — Linux (C++)

- External commands run via `fork()` + `execvp()`; built-ins inside a
  pipeline run in the forked child and exit, while a lone built-in (so
  `cd-eithne` persists) runs in the shell process itself.
- Pipes are real OS pipes: each child gets its stdin/stdout rewired with
  `dup2()` before exec. `<` opens the first stage's stdin, `>`/`>>` the last
  stage's stdout.
- `&` forks without waiting; the shell tracks child PIDs and reaps them
  with `waitpid(..., WNOHANG)`, printing `[done]` notices.
- One subtlety found while testing: the forked `cat-eithne` reads fd 0 with
  raw `read(2)` rather than `std::cin`, because the child's copy of
  `std::cin` still holds input the parent shell buffered for future lines —
  draining it would print those future commands as file content.

### 7. History and scripting

Every non-empty line is appended to an in-memory history (so
`history-eithne` includes itself). Running the shell with a filename as its
argument executes that file line by line instead of reading interactively —
the mode used by `demo.txt` on both OSes.

## Demo walkthrough

1. Start the shell (standalone, or `cargo run` for the Eithne window).
2. `help-eithne` — show the command list.
3. `ls-eithne`, `pwd-eithne` — basics.
4. `mkdir-eithne demo-dir`, `echo-eithne hello from eithne > greeting.txt`, `cat-eithne greeting.txt`.
5. `cat-eithne greeting.txt | cat-eithne` — pipe.
6. `ls` then `ls-omar` — both rejected, shell unaffected.
7. `ping-eithne 127.0.0.1 &` then `jobs-eithne` — background job.
8. Or skip straight to the scripted version: `py windows\eithne_shell.py windows\demo.txt` / `./eithne-shell demo.txt`.

## Troubleshooting

- **`python` opens the Microsoft Store (Windows):** your `python.exe` is the
  Store stub. Use the launcher instead: `py windows\eithne_shell.py`.
- **`Could not find platform independent libraries <prefix>`:** printed by
  Python itself at startup on some installs (seen with the Python 3.14
  install on the dev machine); it is harmless and the shell still works.
- **Eithne opens PowerShell instead of the shell:** the script wasn't found
  next to `eithne.exe`. Run via `cargo run` from the repo root, copy
  `windows\eithne_shell.py` beside `eithne.exe`, or set `EITHNE_SHELL`.
- **Paths with spaces:** quote them, e.g. `cat-eithne "my file.txt"`.
- **`cd-eithne` inside a pipe** has no lasting effect (it runs in a child /
  separate stage) — use it as a standalone command, as in real shells.
