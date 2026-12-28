//! Eithne's built-in personalized shell (native Rust).
//!
//! This is the same shell as `windows/eithne_shell.py`, compiled into
//! eithne.exe itself: Eithne launches its own exe with `--eithne-shell` as
//! the ConPTY child process, so a single portable exe works on any Windows
//! machine — no Python install and no loose script file required.
//!
//! Rule (assignment): every command must end with `-eithne`; wrong or
//! missing suffixes are rejected before anything runs.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::JoinHandle;

const SUFFIX: &str = "-eithne";

const HELP_TEXT: &str = "\
Eithne shell — every command must end with '-eithne'.

Built-ins:
  ls-eithne [-a] [-l] [dir]     list directory contents
  pwd-eithne                     print working directory
  mkdir-eithne [-p] <dir>...     create directories
  cat-eithne <file>...           print file contents (or piped input)
  cd-eithne [dir]                change directory
  echo-eithne <text...>          print text
  clear-eithne                   clear the screen
  history-eithne                 show command history
  jobs-eithne                    show background jobs
  help-eithne                    this help
  exit-eithne                    leave the shell

Operators:  | pipe   > collect output to file   >> append   < read from file   & background
Examples:   ls-eithne | cat-eithne      echo-eithne hi > out.txt      ping-eithne 127.0.0.1 &
Any other program works too, with the suffix: notepad-eithne file.txt
";

#[derive(Debug)]
struct ShellError(String);

impl std::fmt::Display for ShellError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

// ---------------------------------------------------------------------------
// Lexer / parser
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Word,
    Pipe,
    Gt,
    GtGt,
    Lt,
    Amp,
}

fn tokenize(line: &str) -> Result<Vec<(Kind, String)>, ShellError> {
    let chars: Vec<char> = line.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch.is_whitespace() {
            i += 1;
        } else if ch == '|' {
            tokens.push((Kind::Pipe, "|".into()));
            i += 1;
        } else if ch == '>' {
            if i + 1 < chars.len() && chars[i + 1] == '>' {
                tokens.push((Kind::GtGt, ">>".into()));
                i += 2;
            } else {
                tokens.push((Kind::Gt, ">".into()));
                i += 1;
            }
        } else if ch == '<' {
            tokens.push((Kind::Lt, "<".into()));
            i += 1;
        } else if ch == '&' {
            tokens.push((Kind::Amp, "&".into()));
            i += 1;
        } else {
            let mut word = String::new();
            while i < chars.len()
                && !chars[i].is_whitespace()
                && !matches!(chars[i], '|' | '>' | '<' | '&')
            {
                if chars[i] == '"' || chars[i] == '\'' {
                    let quote = chars[i];
                    i += 1;
                    let mut closed = false;
                    while i < chars.len() {
                        if quote == '"'
                            && chars[i] == '\\'
                            && i + 1 < chars.len()
                            && chars[i + 1] == '"'
                        {
                            word.push('"');
                            i += 2;
                        } else if chars[i] == quote {
                            closed = true;
                            break;
                        } else {
                            word.push(chars[i]);
                            i += 1;
                        }
                    }
                    if !closed {
                        return Err(ShellError("unterminated quote".into()));
                    }
                    i += 1; // closing quote
                } else {
                    word.push(chars[i]);
                    i += 1;
                }
            }
            tokens.push((Kind::Word, word));
        }
    }
    Ok(tokens)
}

fn strip_suffix(word: &str) -> Result<String, ShellError> {
    if word.len() > SUFFIX.len() && word.to_lowercase().ends_with(SUFFIX) {
        let base = &word[..word.len() - SUFFIX.len()];
        if !base.is_empty() && !base.ends_with('-') {
            return Ok(base.to_lowercase());
        }
    }
    let guess = word.split('-').next().unwrap_or(word);
    Err(ShellError(format!(
        "'{word}' rejected: every command must end in '{SUFFIX}' (try '{guess}{SUFFIX}')"
    )))
}

struct Parsed {
    stages: Vec<Vec<String>>,
    input_file: Option<String>,
    output_file: Option<String>,
    append: bool,
    background: bool,
}

fn parse(line: &str) -> Result<Parsed, ShellError> {
    let tokens = tokenize(line)?;
    let mut stages: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut input_file = None;
    let mut output_file = None;
    let mut append = false;
    let mut background = false;
    let mut redirect_for: Option<&str> = None;

    for (kind, text) in tokens {
        if let Some(target) = redirect_for.take() {
            if kind != Kind::Word {
                return Err(ShellError(
                    "expected a filename after the redirection operator".into(),
                ));
            }
            match target {
                "in" => input_file = Some(text),
                "out" => {
                    output_file = Some(text);
                    append = false;
                }
                _ => {
                    output_file = Some(text);
                    append = true;
                }
            }
            continue;
        }
        match kind {
            Kind::Pipe => {
                stages.push(std::mem::take(&mut current));
            }
            Kind::Gt => redirect_for = Some("out"),
            Kind::GtGt => redirect_for = Some("append"),
            Kind::Lt => redirect_for = Some("in"),
            Kind::Amp => {
                if background {
                    return Err(ShellError(
                        "'&' may only appear once, at the end of the line".into(),
                    ));
                }
                background = true;
            }
            Kind::Word => {
                if background {
                    return Err(ShellError(
                        "'&' (background) must be at the end of the line".into(),
                    ));
                }
                current.push(text);
            }
        }
    }
    if redirect_for.is_some() {
        return Err(ShellError(
            "expected a filename after the redirection operator".into(),
        ));
    }
    stages.push(current);

    let mut stripped = Vec::new();
    for stage in stages {
        if stage.is_empty() {
            return Err(ShellError("empty command in pipeline".into()));
        }
        let mut v = vec![strip_suffix(&stage[0])?];
        v.extend(stage.into_iter().skip(1));
        stripped.push(v);
    }
    Ok(Parsed {
        stages: stripped,
        input_file,
        output_file,
        append,
        background,
    })
}

// ---------------------------------------------------------------------------
// External command resolution (Windows PATHEXT)
// ---------------------------------------------------------------------------

fn resolve_external(base: &str) -> Option<PathBuf> {
    let exts = env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let direct = dir.join(base);
        if direct.is_file() {
            return Some(direct);
        }
        for ext in exts.split(';').filter(|e| !e.is_empty()) {
            let candidate = dir.join(format!("{base}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
            let candidate = dir.join(format!("{base}{}", ext.to_lowercase()));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn external_command(resolved: &Path, args: &[String]) -> Command {
    let is_batch = resolved
        .extension()
        .map(|e| e.eq_ignore_ascii_case("bat") || e.eq_ignore_ascii_case("cmd"))
        .unwrap_or(false);
    if is_batch {
        let mut cmd = Command::new("cmd");
        cmd.arg("/c").arg(resolved).args(args);
        cmd
    } else {
        let mut cmd = Command::new(resolved);
        cmd.args(args);
        cmd
    }
}

// ---------------------------------------------------------------------------
// Shell
// ---------------------------------------------------------------------------

enum JobKind {
    Child(Child),
    Thread(JoinHandle<()>),
}

struct Job {
    label: String,
    pid: Option<u32>,
    kind: JobKind,
}

struct Shell {
    history: Vec<String>,
    jobs: Vec<Job>,
}

impl Shell {
    fn new() -> Self {
        Shell {
            history: Vec::new(),
            jobs: Vec::new(),
        }
    }

    fn is_builtin(name: &str) -> bool {
        matches!(
            name,
            "ls" | "pwd"
                | "mkdir"
                | "cat"
                | "cd"
                | "echo"
                | "clear"
                | "history"
                | "jobs"
                | "help"
                | "exit"
        )
    }

    fn reap_jobs(&mut self) {
        let mut done_labels = Vec::new();
        self.jobs.retain_mut(|job| match &mut job.kind {
            JobKind::Child(child) => match child.try_wait() {
                Ok(Some(status)) => {
                    done_labels.push(format!(
                        "[done] {} (exit code {})\n",
                        job.label,
                        status.code().unwrap_or(-1)
                    ));
                    false
                }
                Ok(None) => true,
                Err(_) => false,
            },
            JobKind::Thread(handle) => {
                if handle.is_finished() {
                    done_labels.push(format!("[done] {}\n", job.label));
                    false
                } else {
                    true
                }
            }
        });
        for line in done_labels {
            out_write(&line);
        }
    }

    // --- built-ins: each returns (output, exit_code) ---

    fn builtin(
        &mut self,
        base: &str,
        args: &[String],
        input: Option<&str>,
    ) -> (String, i32) {
        match base {
            "pwd" => match env::current_dir() {
                Ok(p) => (format!("{}\n", p.display()), 0),
                Err(e) => (format!("pwd{SUFFIX}: {e}\n"), 1),
            },
            "ls" => Self::builtin_ls(args),
            "mkdir" => Self::builtin_mkdir(args),
            "cat" => Self::builtin_cat(args, input),
            "cd" => Self::builtin_cd(args),
            "echo" => {
                let (args, newline) = if args.first().map(|s| s.as_str()) == Some("-n") {
                    (&args[1..], false)
                } else {
                    (args, true)
                };
                let mut out = args.join(" ");
                if newline {
                    out.push('\n');
                }
                (out, 0)
            }
            "clear" => ("\x1b[2J\x1b[3J\x1b[H".into(), 0),
            "history" => (
                self.history
                    .iter()
                    .enumerate()
                    .map(|(i, l)| format!("{:>4}  {l}\n", i + 1))
                    .collect(),
                0,
            ),
            "jobs" => {
                self.reap_jobs();
                if self.jobs.is_empty() {
                    ("(no background jobs)\n".into(), 0)
                } else {
                    let out = self
                        .jobs
                        .iter()
                        .map(|j| match j.pid {
                            Some(pid) => format!("[{pid}] {}\n", j.label),
                            None => format!("[thread] {}\n", j.label),
                        })
                        .collect();
                    (out, 0)
                }
            }
            "help" => (HELP_TEXT.into(), 0),
            "exit" => (String::new(), 0),
            _ => (format!("eithne: '{base}{SUFFIX}': unknown command\n"), 127),
        }
    }

    fn builtin_ls(args: &[String]) -> (String, i32) {
        let mut show_all = false;
        let mut long_fmt = false;
        let mut path = ".".to_string();
        for a in args {
            if a.len() > 1
                && a.starts_with('-')
                && a[1..].chars().all(|c| c == 'a' || c == 'l')
            {
                show_all |= a.contains('a');
                long_fmt |= a.contains('l');
            } else {
                path = a.clone();
            }
        }
        let p = Path::new(&path);
        if !p.exists() {
            return (format!("ls{SUFFIX}: {path}: no such file or directory\n"), 1);
        }
        if p.is_file() {
            return (format!("{path}\n"), 0);
        }
        let mut entries: Vec<(String, bool, u64)> = Vec::new();
        match fs::read_dir(p) {
            Ok(rd) => {
                for entry in rd.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if !show_all && name.starts_with('.') {
                        continue;
                    }
                    let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                    let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                    entries.push((name, is_dir, size));
                }
            }
            Err(e) => return (format!("ls{SUFFIX}: {path}: {e}\n"), 1),
        }
        entries.sort_by_key(|e| e.0.to_lowercase());
        let out = entries
            .iter()
            .map(|(name, is_dir, size)| {
                if long_fmt {
                    format!("{} {:>10}  {}\n", if *is_dir { 'd' } else { '-' }, size, name)
                } else if *is_dir {
                    format!("{name}/\n")
                } else {
                    format!("{name}\n")
                }
            })
            .collect();
        (out, 0)
    }

    fn builtin_mkdir(args: &[String]) -> (String, i32) {
        let mut parents = false;
        let mut dirs = Vec::new();
        for a in args {
            if a == "-p" {
                parents = true;
            } else {
                dirs.push(a.clone());
            }
        }
        if dirs.is_empty() {
            return (format!("mkdir{SUFFIX}: missing operand\n"), 1);
        }
        let mut out = String::new();
        let mut code = 0;
        for d in dirs {
            let result = if parents {
                fs::create_dir_all(&d)
            } else {
                fs::create_dir(&d)
            };
            if let Err(e) = result {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    out.push_str(&format!("mkdir{SUFFIX}: {d}: already exists\n"));
                } else {
                    out.push_str(&format!("mkdir{SUFFIX}: {d}: {}\n", e.kind()));
                }
                code = 1;
            }
        }
        (out, code)
    }

    fn builtin_cat(args: &[String], input: Option<&str>) -> (String, i32) {
        if args.is_empty() {
            return (input.unwrap_or("").to_string(), 0);
        }
        let mut out = String::new();
        let mut code = 0;
        for name in args {
            match fs::read(name) {
                Ok(bytes) => out.push_str(&String::from_utf8_lossy(&bytes)),
                Err(e) => {
                    out.push_str(&format!("cat{SUFFIX}: {name}: {}\n", e.kind()));
                    code = 1;
                }
            }
        }
        (out, code)
    }

    fn builtin_cd(args: &[String]) -> (String, i32) {
        let target = if let Some(first) = args.first() {
            if first == "~" {
                env::var("USERPROFILE").unwrap_or_else(|_| "~".into())
            } else {
                first.clone()
            }
        } else {
            env::var("USERPROFILE").unwrap_or_else(|_| ".".into())
        };
        match env::set_current_dir(&target) {
            Ok(()) => (String::new(), 0),
            Err(e) => (format!("cd{SUFFIX}: {target}: {e}\n"), 1),
        }
    }

    // --- execution ---

    fn emit(text: &str, output_file: &Option<String>, append: bool) -> Result<(), ShellError> {
        match output_file {
            None => {
                out_write(text);
                Ok(())
            }
            Some(path) => {
                let mut opts = OpenOptions::new();
                opts.write(true).create(true);
                if append {
                    opts.append(true);
                } else {
                    opts.truncate(true);
                }
                let mut fh = opts
                    .open(path)
                    .map_err(|e| ShellError(format!("{path}: {e}")))?;
                fh.write_all(text.as_bytes())
                    .map_err(|e| ShellError(format!("{path}: {e}")))
            }
        }
    }

    fn read_input(input_file: &Option<String>) -> Result<Option<String>, ShellError> {
        match input_file {
            None => Ok(None),
            Some(path) => fs::read_to_string(path)
                .map(Some)
                .map_err(|e| ShellError(format!("{path}: {}", e.kind()))),
        }
    }

    /// Run a pipeline, threading each stage's output into the next stage's
    /// input. Returns the last stage's exit code.
    fn run_pipeline(
        &mut self,
        stages: &[Vec<String>],
        mut data: Option<String>,
        output_file: &Option<String>,
        append: bool,
        silent: bool,
    ) -> i32 {
        let mut code = 0;
        for stage in stages {
            let base = &stage[0];
            let args = &stage[1..];
            if Self::is_builtin(base) {
                if base == "exit" {
                    err_write(&format!("eithne: 'exit{SUFFIX}' can only be used on its own\n"));
                    code = 1;
                    data = Some(String::new());
                    continue;
                }
                let (out, c) = self.builtin(base, args, data.as_deref());
                code = c;
                data = Some(out);
            } else {
                match resolve_external(base) {
                    None => {
                        err_write(&format!("eithne: '{base}{SUFFIX}': unknown command\n"));
                        code = 127;
                        data = Some(String::new());
                    }
                    Some(resolved) => {
                        let input_bytes = data.clone().unwrap_or_default();
                        let mut cmd = external_command(&resolved, args);
                        cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
                        match cmd.spawn() {
                            Ok(mut child) => {
                                if let Some(mut stdin) = child.stdin.take() {
                                    let bytes = input_bytes.into_bytes();
                                    std::thread::spawn(move || {
                                        let _ = stdin.write_all(&bytes);
                                    });
                                }
                                match child.wait_with_output() {
                                    Ok(output) => {
                                        code = output.status.code().unwrap_or(1);
                                        data = Some(
                                            String::from_utf8_lossy(&output.stdout).into_owned(),
                                        );
                                    }
                                    Err(e) => {
                                        err_write(&format!("eithne: {base}{SUFFIX}: {e}\n"));
                                        code = 1;
                                        data = Some(String::new());
                                    }
                                }
                            }
                            Err(e) => {
                                err_write(&format!("eithne: '{base}{SUFFIX}': {e}\n"));
                                code = 127;
                                data = Some(String::new());
                            }
                        }
                    }
                }
            }
        }
        if !silent {
            if let Err(e) = Self::emit(data.as_deref().unwrap_or(""), output_file, append) {
                err_write(&format!("eithne: {e}\n"));
                return 1;
            }
        } else if let Some(path) = output_file {
            let _ = Self::emit(data.as_deref().unwrap_or(""), &Some(path.clone()), append);
        }
        code
    }

    fn run_background(
        &mut self,
        parsed: &Parsed,
        data: Option<String>,
        line: &str,
    ) -> bool {
        let stages = &parsed.stages;
        if stages.len() == 1 && !Self::is_builtin(&stages[0][0]) && stages[0][0] != "exit" {
            let base = &stages[0][0];
            let args = &stages[0][1..];
            let Some(resolved) = resolve_external(base) else {
                err_write(&format!("eithne: '{base}{SUFFIX}': unknown command\n"));
                return true;
            };
            let mut cmd = external_command(&resolved, args);
            if data.is_some() {
                cmd.stdin(Stdio::piped());
            } else {
                attach_console_stdio(&mut cmd);
            }
            if let Some(out_path) = &parsed.output_file
                && let Ok(fh) = OpenOptions::new()
                    .write(true)
                    .create(true)
                    .append(parsed.append)
                    .truncate(!parsed.append)
                    .open(out_path)
                {
                    cmd.stdout(Stdio::from(fh));
                }
            match cmd.spawn() {
                Ok(mut child) => {
                    if let (Some(input), Some(mut stdin)) = (&data, child.stdin.take()) {
                        let bytes = input.clone().into_bytes();
                        std::thread::spawn(move || {
                            let _ = stdin.write_all(&bytes);
                        });
                    }
                    let pid = child.id();
                    out_write(&format!("[background] pid {pid}: {line}\n"));
                    self.jobs.push(Job {
                        label: line.to_string(),
                        pid: Some(pid),
                        kind: JobKind::Child(child),
                    });
                }
                Err(e) => err_write(&format!("eithne: '{base}{SUFFIX}': {e}\n")),
            }
            return true;
        }

        // Built-ins / pipelines in the background: run on a thread, output
        // discarded unless redirected to a file.
        let stages_owned = stages.clone();
        let output_owned = parsed.output_file.clone();
        let append = parsed.append;
        let history_snapshot = self.history.clone();
        let label = line.to_string();
        let handle = std::thread::spawn(move || {
            let mut shell = Shell {
                history: history_snapshot,
                jobs: Vec::new(),
            };
            shell.run_pipeline(&stages_owned, data, &output_owned, append, true);
        });
        out_write(&format!("[background] {line}\n"));
        self.jobs.push(Job {
            label,
            pid: None,
            kind: JobKind::Thread(handle),
        });
        true
    }

    /// Execute one line. Returns false only when the shell should exit.
    fn execute_line(&mut self, raw: &str) -> bool {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            return true;
        }
        self.history.push(line.to_string());
        self.reap_jobs();

        let parsed = match parse(line) {
            Ok(p) => p,
            Err(e) => {
                err_write(&format!("eithne: {e}\n"));
                return true;
            }
        };

        if parsed.stages.len() == 1 && parsed.stages[0][0] == "exit" {
            return false;
        }

        let data = match Self::read_input(&parsed.input_file) {
            Ok(d) => d,
            Err(e) => {
                err_write(&format!("eithne: {e}\n"));
                return true;
            }
        };

        if parsed.background {
            return self.run_background(&parsed, data, line);
        }

        // Update terminal tab title while a foreground command runs.
        set_osc_title(line);

        // Single built-in: run in-process (cd persists).
        if parsed.stages.len() == 1 && Self::is_builtin(&parsed.stages[0][0]) {
            let base = parsed.stages[0][0].clone();
            let args: Vec<String> = parsed.stages[0][1..].to_vec();
            let (out, _) = self.builtin(&base, &args, data.as_deref());
            if let Err(e) = Self::emit(&out, &parsed.output_file, parsed.append) {
                err_write(&format!("eithne: {e}\n"));
            }
            set_osc_title("eithne");
            return true;
        }

        // Single external with no pipe/redirect: inherit the console so
        // interactive programs work normally.
        if parsed.stages.len() == 1 && data.is_none() && parsed.output_file.is_none() {
            let base = &parsed.stages[0][0];
            let args = &parsed.stages[0][1..];
            match resolve_external(base) {
                None => err_write(&format!("eithne: '{base}{SUFFIX}': unknown command\n")),
                Some(resolved) => {
                    let mut cmd = external_command(&resolved, args);
                    attach_console_stdio(&mut cmd);
                    match cmd.status() {
                        Ok(_) => {}
                        Err(e) => err_write(&format!("eithne: '{base}{SUFFIX}': {e}\n")),
                    }
                }
            }
            set_osc_title("eithne");
            return true;
        }

        self.run_pipeline(
            &parsed.stages,
            data,
            &parsed.output_file,
            parsed.append,
            false,
        );
        set_osc_title("eithne");
        true
    }

    fn prompt(&self) -> String {
        let cwd = env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| ".".into());
        // Light-blue prompt like the reference (typed input stays default fg).
        format!("\x1b[38;2;159;195;216meithne:{cwd}> \x1b[0m")
    }

    fn repl(&mut self) -> i32 {
        out_write(&format!(
            "eithne\nevery command ends in {SUFFIX}:\n  ls{SUFFIX}  pwd{SUFFIX}  mkdir{SUFFIX} <name>  cat{SUFFIX} <file>\n  cd{SUFFIX} <dir>  echo{SUFFIX} <text>  clear{SUFFIX}\n  history{SUFFIX}  jobs{SUFFIX}  help{SUFFIX}  exit{SUFFIX}\ntype help{SUFFIX} for the full list\n"
        ));
        loop {
            self.reap_jobs();
            out_write(&self.prompt());
            let Some(line) = read_line() else {
                return 0; // EOF
            };
            if !self.execute_line(&line) {
                return 0;
            }
        }
    }

    fn run_script(&mut self, path: &str) -> i32 {
        let content = match fs::read_to_string(path) {
            Ok(c) => c,
            Err(e) => {
                err_write(&format!("eithne: cannot read script '{path}': {e}\n"));
                return 2;
            }
        };
        for raw in content.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            out_write(&format!("{}{line}\n", self.prompt()));
            if !self.execute_line(line) {
                break;
            }
        }
        0
    }
}

fn set_osc_title(title: &str) {
    out_write(&format!("\x1b]0;{title}\x07"));
}

fn set_title() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::SetConsoleTitleW;
        let title: Vec<u16> = "eithne\0".encode_utf16().collect();
        unsafe {
            SetConsoleTitleW(title.as_ptr());
        }
        set_osc_title("eithne");
    }
}

/// eithne.exe is a GUI-subsystem app: when it is re-executed as the ConPTY
/// shell child, its std handles start out invalid and the Rust runtime
/// replaces them with NUL handles before `main()` even runs (so `std::io`
/// stdin reads EOF and stdout discards). To work under ConPTY at all, this
/// shell does its own console IO with raw Win32 handles opened on
/// CONIN$/CONOUT$ (the pseudo-console), bypassing `std::io` for the REPL.
///
/// Handles are leaked for the process lifetime (the shell runs until exit).
#[cfg(windows)]
mod rawio {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::OnceLock;

    static IN_H: OnceLock<usize> = OnceLock::new();
    static OUT_H: OnceLock<usize> = OnceLock::new();
    static ERR_H: OnceLock<usize> = OnceLock::new();
    /// True when input came from the inherited std handle (raw pipe from
    /// the GUI, no console echo/line editing) rather than a CONIN$ console
    /// handle (cooked mode, conhost echoes already).
    static ECHO_RAW: OnceLock<bool> = OnceLock::new();

    unsafe extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *mut std::ffi::c_void,
            creation: u32,
            flags: u32,
            template: *mut std::ffi::c_void,
        ) -> *mut std::ffi::c_void;
        fn ReadFile(
            handle: *mut std::ffi::c_void,
            buffer: *mut u8,
            to_read: u32,
            read: *mut u32,
            overlapped: *mut std::ffi::c_void,
        ) -> i32;
        fn WriteFile(
            handle: *mut std::ffi::c_void,
            buffer: *const u8,
            to_write: u32,
            written: *mut u32,
            overlapped: *mut std::ffi::c_void,
        ) -> i32;
        fn SetStdHandle(which: i32, handle: *mut std::ffi::c_void) -> i32;
        fn GetStdHandle(which: i32) -> *mut std::ffi::c_void;
        fn DuplicateHandle(
            src_process: *mut std::ffi::c_void,
            src_handle: *mut std::ffi::c_void,
            dst_process: *mut std::ffi::c_void,
            dst_handle: *mut *mut std::ffi::c_void,
            access: u32,
            inherit: i32,
            options: u32,
        ) -> i32;
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
    }

    fn bad(h: *mut std::ffi::c_void) -> bool {
        h.is_null() || h as isize == -1
    }

    fn open_console(name: &str, access: u32) -> usize {
        let wide: Vec<u16> = OsStr::new(name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let h = unsafe {
            CreateFileW(
                wide.as_ptr(),
                access,
                0x0000_0003, // FILE_SHARE_READ | FILE_SHARE_WRITE
                std::ptr::null_mut(),
                3, // OPEN_EXISTING
                0,
                std::ptr::null_mut(),
            )
        };
        if bad(h) {
            0
        } else {
            h as usize
        }
    }

    pub fn ensure() {
        // Prefer fresh CONIN$/CONOUT$ handles; fall back to the inherited
        // std handles (which ConPty::spawn now sets explicitly to the
        // pseudo-console ends — a GUI-subsystem child has no console
        // attached, so CONIN$ opens fail but the inherited handles work).
        let std_fallback = |which: i32| -> usize {
            let h = unsafe { GetStdHandle(which) };
            if bad(h) {
                0
            } else {
                h as usize
            }
        };
        let (in_h, echo_raw) = {
            let h = open_console("CONIN$", 0x8000_0000);
            if h != 0 {
                (h, false)
            } else {
                (std_fallback(-10), true)
            }
        };
        let _ = ECHO_RAW.set(echo_raw);
        let out_h = {
            let h = open_console("CONOUT$", 0x4000_0000);
            if h != 0 {
                h
            } else {
                std_fallback(-11)
            }
        };
        let err_h = {
            let h = open_console("CONOUT$", 0x4000_0000);
            if h != 0 {
                h
            } else {
                std_fallback(-12)
            }
        };

        let _ = IN_H.set(in_h);
        let _ = OUT_H.set(out_h);
        let _ = ERR_H.set(err_h);
        unsafe {
            if in_h != 0 {
                SetStdHandle(-10, in_h as *mut std::ffi::c_void);
            }
            if out_h != 0 {
                SetStdHandle(-11, out_h as *mut std::ffi::c_void);
            }
            if err_h != 0 {
                SetStdHandle(-12, err_h as *mut std::ffi::c_void);
            }
        }
    }

    fn write_all(handle: usize, text: &str) {
        if handle == 0 {
            return;
        }
        // Console output needs CRLF: a bare \n only moves down, leaving the
        // column stranded (Python does this translation in text mode for us).
        let mut translated: Vec<u8> = Vec::with_capacity(text.len() + 8);
        let mut prev = 0u8;
        for &b in text.as_bytes() {
            if b == b'\n' && prev != b'\r' {
                translated.push(b'\r');
            }
            translated.push(b);
            prev = b;
        }
        let bytes = &translated[..];
        let mut off = 0;
        while off < bytes.len() {
            let mut written: u32 = 0;
            let ok = unsafe {
                WriteFile(
                    handle as *mut std::ffi::c_void,
                    bytes[off..].as_ptr(),
                    (bytes.len() - off) as u32,
                    &mut written,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 || written == 0 {
                break;
            }
            off += written as usize;
        }
    }

    pub fn out(text: &str) {
        match OUT_H.get() {
            Some(&h) if h != 0 => write_all(h, text),
            _ => print!("{text}"),
        }
    }

    pub fn err(text: &str) {
        match ERR_H.get() {
            Some(&h) if h != 0 => write_all(h, text),
            _ => eprint!("{text}"),
        }
    }

    /// Read one line (without trailing newline handling by caller).
    /// Returns None on EOF/error before any byte.
    pub fn read_line() -> Option<String> {
        let handle = *IN_H.get()?;
        if handle == 0 {
            return None;
        }
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            let mut read: u32 = 0;
            let ok = unsafe {
                ReadFile(
                    handle as *mut std::ffi::c_void,
                    byte.as_mut_ptr(),
                    1,
                    &mut read,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 || read == 0 {
                if buf.is_empty() {
                    return None;
                }
                break;
            }
            // The GUI forwards Enter as '\r' and other keys as raw bytes on
            // the pseudo-console input pipe — there is no console echo or
            // line editing on this path, so do it ourselves.
            let echo_raw = ECHO_RAW.get().copied().unwrap_or(false);
            match byte[0] {
                b'\n' | b'\r' => {
                    if echo_raw {
                        out("\r\n");
                    }
                    break;
                }
                0x7f | 0x08 => {
                    buf.pop();
                    if echo_raw {
                        out("\u{8} \u{8}");
                    }
                }
                0x03 => {
                    // Ctrl-C: discard the current line.
                    if echo_raw {
                        out("^C\r\n");
                    }
                    return Some(String::new());
                }
                b => {
                    buf.push(b);
                    if echo_raw {
                        out(&String::from_utf8_lossy(&[b]));
                    }
                }
            }
        }
        Some(String::from_utf8_lossy(&buf).into_owned())
    }

    /// A duplicated std handle as `Stdio`, for external child processes.
    pub fn dup_stdio(which: u8) -> Option<std::process::Stdio> {
        use std::os::windows::io::FromRawHandle;
        let src = match which {
            0 => *IN_H.get()?,
            1 => *OUT_H.get()?,
            _ => *ERR_H.get()?,
        };
        if src == 0 {
            return None;
        }
        let mut dup: *mut std::ffi::c_void = std::ptr::null_mut();
        let ok = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                src as *mut std::ffi::c_void,
                GetCurrentProcess(),
                &mut dup,
                0,
                0,
                0x0000_0002, // DUPLICATE_SAME_ACCESS
            )
        };
        if ok == 0 || dup.is_null() {
            return None;
        }
        let file = unsafe { std::fs::File::from_raw_handle(dup) };
        Some(std::process::Stdio::from(file))
    }
}

#[cfg(windows)]
fn ensure_console_std() {
    rawio::ensure();
}

#[cfg(not(windows))]
fn ensure_console_std() {}

fn out_write(text: &str) {
    #[cfg(windows)]
    rawio::out(text);
    #[cfg(not(windows))]
    print!("{text}");
}

fn err_write(text: &str) {
    #[cfg(windows)]
    rawio::err(text);
    #[cfg(not(windows))]
    eprint!("{text}");
}

/// Give an external child our raw console handles for inherited stdio.
fn attach_console_stdio(cmd: &mut Command) {
    #[cfg(windows)]
    {
        if let Some(s) = rawio::dup_stdio(0) {
            cmd.stdin(s);
        }
        if let Some(s) = rawio::dup_stdio(1) {
            cmd.stdout(s);
        }
        if let Some(s) = rawio::dup_stdio(2) {
            cmd.stderr(s);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

fn read_line() -> Option<String> {
    #[cfg(windows)]
    {
        rawio::read_line()
    }
    #[cfg(not(windows))]
    {
        let mut line = String::new();
        match io::stdin().lock().read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(line),
        }
    }
}

/// Entry point for `eithne.exe --eithne-shell [script]`.
pub fn run() -> i32 {
    ensure_console_std();
    set_title();
    let mut shell = Shell::new();
    let args: Vec<String> = env::args().collect();
    if args.len() > 2 {
        shell.run_script(&args[2])
    } else if args.len() > 1 && args[1] != "--eithne-shell" {
        shell.run_script(&args[1])
    } else {
        shell.repl()
    }
}
