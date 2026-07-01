use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{self, Write};
use std::iter::Peekable;
use std::process;
use std::rc::Rc;
use std::str::Chars;
use std::{
    env, fs,
    path::{Path, PathBuf},
};

use rustyline::completion::{Completer, Pair};
use rustyline::error::ReadlineError;
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::history::DefaultHistory;
use rustyline::validate::Validator;
use rustyline::{CompletionType, Config, Context, Editor, Helper};

const BUILTIN_COMMANDS: [&str; 9] = [
    "cd", "complete", "declare", "echo", "exit", "history", "jobs", "pwd", "type",
];

/// Whether `name` is a valid shell variable identifier: a leading letter or
/// underscore, then letters, digits, or underscores.
fn is_valid_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c == '_' || c.is_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c == '_' || c.is_alphanumeric())
}

/// Builtins matching `prefix`, each with a trailing space so the next word can
/// follow.
fn builtin_completions(prefix: &str) -> Vec<String> {
    BUILTIN_COMMANDS
        .iter()
        .filter(|builtin| builtin.starts_with(prefix))
        .map(|builtin| format!("{builtin} "))
        .collect()
}

/// Executables on `path` whose name matches `prefix`, each with a trailing
/// space.
fn executable_completions(prefix: &str, path: &OsStr) -> Vec<String> {
    let mut names = Vec::new();

    for dir in env::split_paths(&path) {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with(prefix) {
                continue;
            }
            let full = entry.path();
            if full.is_file() && is_executable(&full) {
                names.push(format!("{name} "));
            }
        }
    }

    names
}

/// Filesystem completions for an argument `word`, sorted and de-duplicated. The
/// word may carry a directory prefix (e.g. `dir/sub/frag`): that prefix is split
/// off, its directory is listed, and the trailing fragment is matched against
/// the entries — the prefix is preserved in each replacement so nested paths
/// complete in place. A matched directory ends in `/` (so completion continues
/// into it); a matched file ends in a space (so the next word can follow).
fn filename_completions(word: &str) -> Vec<String> {
    let (dir_part, fragment) = match word.rfind('/') {
        Some(i) => word.split_at(i + 1), // dir_part keeps the trailing '/'
        None => ("", word),
    };
    let dir = if dir_part.is_empty() {
        Path::new(".")
    } else {
        Path::new(dir_part)
    };

    let mut names = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return names;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(fragment) {
            continue;
        }
        let suffix = if entry.path().is_dir() { "/" } else { " " };
        names.push(format!("{dir_part}{name}{suffix}"));
    }
    names.sort();
    names.dedup();
    names
}

/// All command-name completions for `prefix` (builtins and `$PATH`
/// executables), sorted and de-duplicated so identical names appear once.
fn command_completions(prefix: &str) -> Vec<String> {
    let mut names = builtin_completions(prefix);
    if let Some(path) = env::var_os("PATH") {
        names.extend(executable_completions(prefix, &path));
    }
    names.sort();
    names.dedup();
    names
}

/// Registered `complete -C` specifications: command name -> completer program
/// path. Shared between `main` (which writes via the `complete` builtin) and the
/// line editor's helper (which reads to run the completer on TAB).
type CompletionSpecs = Rc<RefCell<HashMap<String, String>>>;

/// Run a registered `-C` completer program for an argument being completed,
/// following bash's contract: argv is `<command> <current-word> <prev-word>`
/// and `COMP_LINE`/`COMP_POINT` describe the whole line. Each stdout line
/// becomes a candidate (with a trailing space, like other completions).
fn programmable_completions(
    completer: &str,
    line: &str,
    pos: usize,
    command: &str,
    word: &str,
    prev: &str,
) -> Vec<String> {
    let output = process::Command::new(completer)
        .args([command, word, prev])
        .env("COMP_LINE", line)
        .env("COMP_POINT", pos.to_string())
        .output();

    match output {
        Ok(out) => String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|line| format!("{line} "))
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Tab-completion provider for the line editor.
struct ShellHelper {
    completions: CompletionSpecs,
}

impl Completer for ShellHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let prefix = &line[..pos];

        // The word under the cursor starts just after the last whitespace.
        let word_start = prefix
            .rfind(char::is_whitespace)
            .map(|i| i + 1)
            .unwrap_or(0);
        let word = &prefix[word_start..];

        // The first word is the command name; anything after it is an argument.
        let replacements = if prefix[..word_start].trim().is_empty() {
            command_completions(word)
        } else {
            // A registered `complete -C` program takes precedence for that
            // command's arguments; otherwise fall back to filename completion.
            let command = line.split_whitespace().next().unwrap_or("");
            let completer = self.completions.borrow().get(command).cloned();
            match completer {
                Some(path) => {
                    let prev = prefix[..word_start].split_whitespace().last().unwrap_or("");
                    programmable_completions(&path, line, pos, command, word, prev)
                }
                None => filename_completions(word),
            }
        };

        let candidates = replacements
            .into_iter()
            .map(|replacement| Pair {
                display: replacement.trim_end().to_string(),
                replacement,
            })
            .collect();

        Ok((word_start, candidates))
    }
}

// The line editor needs these traits too; the defaults are fine for now.
impl Hinter for ShellHelper {
    type Hint = String;
}
impl Highlighter for ShellHelper {}
impl Validator for ShellHelper {}
impl Helper for ShellHelper {}

/// A parsed command line.
enum Command {
    Cd { path: String },
    Echo { args: Vec<String> },
    Exit { code: i32 },
    Complete { args: Vec<String> },
    Declare { args: Vec<String> },
    History { args: Vec<String> },
    Jobs,
    Pwd,
    Type { target: String },
    External { program: String, args: Vec<String> },
    Empty,
}

/// Split a command line into tokens, honoring quoting and backslash escapes:
/// the contents of a `'...'` or `"..."` span are taken literally (spaces
/// included) with the quotes removed, and the other quote character is literal
/// inside a span. Outside quotes a backslash escapes the next character (so
/// `\ ` is a literal space, `\\` a literal backslash). Segments that touch
/// without whitespace join into one token.
/// Read a variable name following a `$`: either `{NAME}` or a bare run of
/// identifier characters (leading letter/underscore). Returns `None` when `$`
/// is not followed by a valid name, so the caller can keep it literal.
fn read_var_name(chars: &mut Peekable<Chars>) -> Option<String> {
    if chars.peek() == Some(&'{') {
        chars.next(); // consume '{'
        let mut name = String::new();
        for c in chars.by_ref() {
            if c == '}' {
                break;
            }
            name.push(c);
        }
        Some(name)
    } else {
        match chars.peek() {
            Some(&c) if c == '_' || c.is_alphabetic() => {
                let mut name = String::new();
                while let Some(&c) = chars.peek() {
                    if c == '_' || c.is_alphanumeric() {
                        name.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                Some(name)
            }
            _ => None,
        }
    }
}

/// Split a command line into tokens, expanding `$VAR` / `${VAR}` against
/// `variables` everywhere except inside single quotes. An expansion that yields
/// nothing contributes no characters, so a bare unset variable drops the word.
fn tokenize(input: &str, variables: &HashMap<String, String>) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut has_token = false; // a token started (so even `''` yields an empty arg)

    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                current.push(c);
            }
        } else if c == '$' {
            // Expansion applies unquoted and inside double quotes. An unset or
            // empty variable adds nothing; `$` before no valid name stays literal.
            match read_var_name(&mut chars) {
                Some(name) => {
                    if let Some(value) = variables.get(&name) {
                        if !value.is_empty() {
                            current.push_str(value);
                            has_token = true;
                        }
                    }
                }
                None => {
                    current.push('$');
                    has_token = true;
                }
            }
        } else if in_double {
            if c == '"' {
                in_double = false;
            } else if c == '\\' {
                // Inside double quotes a backslash only escapes ", \, $, ` and a
                // newline; before anything else it stays literal.
                match chars.next() {
                    Some(n @ ('"' | '\\' | '$' | '`')) => current.push(n),
                    Some('\n') => {} // line continuation
                    Some(n) => {
                        current.push('\\');
                        current.push(n);
                    }
                    None => current.push('\\'),
                }
            } else {
                current.push(c);
            }
        } else if c == '\\' {
            // Outside quotes: the next character is taken literally.
            if let Some(next) = chars.next() {
                current.push(next);
                has_token = true;
            }
        } else if c == '\'' {
            in_single = true;
            has_token = true;
        } else if c == '"' {
            in_double = true;
            has_token = true;
        } else if c.is_whitespace() {
            if has_token {
                tokens.push(std::mem::take(&mut current));
                has_token = false;
            }
        } else {
            current.push(c);
            has_token = true;
        }
    }

    if has_token {
        tokens.push(current);
    }
    tokens
}

impl Command {
    /// Build a command from words that have already been tokenized and had any
    /// redirections stripped out.
    fn from_words(words: Vec<String>) -> Command {
        let mut tokens = words.into_iter();

        let Some(name) = tokens.next() else {
            return Command::Empty;
        };
        let args: Vec<String> = tokens.collect();

        match name.as_str() {
            "cd" => Command::Cd {
                path: args.into_iter().next().unwrap_or_default(),
            },
            "echo" => Command::Echo { args },
            "exit" => {
                // `exit` defaults to status 0; `exit <code>` uses the given code.
                let code = args.first().and_then(|s| s.parse().ok()).unwrap_or(0);
                Command::Exit { code }
            }
            "complete" => Command::Complete { args },
            "declare" => Command::Declare { args },
            "history" => Command::History { args },
            "jobs" => Command::Jobs,
            "pwd" => Command::Pwd,
            "type" => Command::Type {
                target: args.into_iter().next().unwrap_or_default(),
            },
            _ => Command::External {
                program: name,
                args,
            },
        }
    }
}

/// A redirection target: write the given file descriptor (1 = stdout,
/// 2 = stderr) to this file, truncating it (or appending when `append`).
struct Redirect {
    fd: u8,
    path: String,
    append: bool,
}

/// Pull a trailing redirection out of the token list, returning the remaining
/// command words and the redirection (if any). Operators: `>`/`1>` truncate
/// stdout, `>>`/`1>>` append stdout, `2>` truncates stderr, `2>>` appends
/// stderr. The last redirection wins, matching shell behavior.
fn split_redirect(tokens: Vec<String>) -> (Vec<String>, Option<Redirect>) {
    let mut words = Vec::new();
    let mut redirect = None;
    let mut tokens = tokens.into_iter();

    while let Some(tok) = tokens.next() {
        // (fd, append) for the operator, if this token is one.
        let spec = match tok.as_str() {
            ">" | "1>" => Some((1, false)),
            ">>" | "1>>" => Some((1, true)),
            "2>" => Some((2, false)),
            "2>>" => Some((2, true)),
            _ => None,
        };

        match spec {
            Some((fd, append)) => {
                if let Some(path) = tokens.next() {
                    redirect = Some(Redirect { fd, path, append });
                }
            }
            None => words.push(tok),
        }
    }

    (words, redirect)
}

/// Open a redirection target for writing, truncating or appending as requested.
fn open_redirect(redirect: &Redirect) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true);
    if redirect.append {
        options.append(true);
    } else {
        options.truncate(true);
    }
    options.open(&redirect.path)
}

/// Send a builtin's output line either to its redirect file or to stdout. A
/// stderr redirect (`2>`) does not capture the builtin's stdout, but its target
/// file is still created (and left empty), matching shell behavior.
fn emit(out: String, redirect: &Option<Redirect>) -> Action {
    match redirect {
        Some(r) if r.fd == 1 => {
            match open_redirect(r) {
                Ok(mut file) => {
                    let _ = writeln!(file, "{out}");
                }
                Err(e) => eprintln!("{}: {e}", r.path),
            }
            Action::Continue
        }
        Some(r) => {
            if let Err(e) = open_redirect(r) {
                eprintln!("{}: {e}", r.path);
            }
            Action::Print(out)
        }
        None => Action::Print(out),
    }
}

/// What the REPL should do after evaluating a line.
enum Action {
    /// Print this line to stdout.
    Print(String),
    /// Terminate the shell with the given exit code.
    Exit(i32),
    /// Show the command history (the `history` builtin); the args carry an
    /// optional entry count. Handled in `main`, which owns the history.
    History(Vec<String>),
    /// List background jobs (the `jobs` builtin). Handled in `main`, which owns
    /// the job table.
    Jobs,
    /// Run the `declare` builtin with these args. Handled in `main`, which owns
    /// the shell variables.
    Declare(Vec<String>),
    /// Run the `complete` builtin with these args. Handled in `main`, which owns
    /// the completion-spec registry.
    Complete(Vec<String>),
    /// An external command launched in the background (trailing `&`). `main`
    /// owns the job table, so it assigns the job number and prints `[n] <pid>`.
    Background {
        child: process::Child,
        command: String,
    },
    /// Nothing to print (empty line or external program already ran).
    Continue,
}

/// Parse a history file's contents into entries (one non-empty line each).
fn read_history_lines(contents: &str) -> Vec<String> {
    contents
        .lines()
        .filter(|line| !line.is_empty())
        .map(String::from)
        .collect()
}

/// Serialize history entries for a history file: one entry per line.
fn history_file_contents(entries: &[String]) -> String {
    entries.iter().map(|entry| format!("{entry}\n")).collect()
}

/// Append the given entries to a history file, creating it if absent.
fn append_history_file(path: &str, entries: &[String]) {
    let pending = history_file_contents(entries);
    if let Ok(mut file) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = file.write_all(pending.as_bytes());
    }
}

/// Format one line of `jobs` output, matching bash:
/// `[<n>]<marker>  <Status>                 <command>[ &]`. The marker is `+`
/// for the current job, `-` for the previous one, or a space otherwise; a
/// still-running job carries a trailing ` &`.
fn format_job_line(number: usize, marker: char, status: &str, command: &str) -> String {
    let trailing = if status == "Running" { " &" } else { "" };
    format!("[{number}]{marker}  {status}{}{command}{trailing}", " ".repeat(17))
}

/// The job marker for the entry at `index` in a table of `count` jobs: `+` for
/// the most recent (current) job, `-` for the one before it, else a space.
fn job_marker(index: usize, count: usize) -> char {
    if index + 1 == count {
        '+'
    } else if index + 2 == count {
        '-'
    } else {
        ' '
    }
}

/// Format the `history` builtin output: each entry numbered from 1, optionally
/// limited to the last `n` entries when the first arg is a count.
fn format_history(history: &[String], args: &[String]) -> Vec<String> {
    let start = match args.first().and_then(|n| n.parse::<usize>().ok()) {
        Some(count) => history.len().saturating_sub(count),
        None => 0,
    };

    history
        .iter()
        .enumerate()
        .skip(start)
        .map(|(index, entry)| format!("{:>5}  {entry}", index + 1))
        .collect()
}

impl Action {
    #[cfg(test)]
    fn printed(self) -> Option<String> {
        match self {
            Action::Print(s) => Some(s),
            _ => None,
        }
    }
}

#[cfg(unix)]
fn is_executable(path: &PathBuf) -> bool {
    if let Ok(metadata) = fs::metadata(path) {
        use std::os::unix::fs::PermissionsExt;

        let permissions = metadata.permissions();
        let mode = permissions.mode();
        // Check if any execute bit is set: owner, group, or others
        mode & 0o111 != 0
    } else {
        false
    }
}

#[cfg(windows)]
fn is_executable(path: &PathBuf) -> bool {
    // On Windows, just check the extension
    if let Some(ext) = path.extension() {
        matches!(
            ext.to_str().map(|s| s.to_lowercase().as_str()),
            Some("exe" | "bat" | "cmd")
        )
    } else {
        false
    }
}

fn find_command_in_path(cmd: &str, path_var: &OsStr) -> Option<PathBuf> {
    env::split_paths(&path_var)
        .map(|dir| dir.join(cmd)) // Build full path
        .find(|full_path| full_path.is_file() && is_executable(full_path)) // Return the first that exists
}

/// Spawn an external program and wait for it. Stdio is inherited unless stdout
/// is redirected to a file.
fn run_external(program: &str, args: &[String], redirect: &Option<Redirect>) {
    let mut command = process::Command::new(program);
    command.args(args);

    if let Some(r) = redirect {
        match open_redirect(r) {
            Ok(file) => {
                if r.fd == 2 {
                    command.stderr(file);
                } else {
                    command.stdout(file);
                }
            }
            Err(e) => {
                eprintln!("{}: {e}", r.path);
                return;
            }
        }
    }

    match command.status() {
        Ok(_status) => {}
        Err(e) => eprintln!("{program}: failed to execute: {e}"),
    }
}

/// Spawn an external program in the background (trailing `&`), returning the
/// running child without waiting for it. Stdio is inherited so the job's output
/// still reaches the terminal, unless stdout/stderr is redirected to a file.
fn spawn_background(
    program: &str,
    args: &[String],
    redirect: &Option<Redirect>,
) -> io::Result<process::Child> {
    let mut command = process::Command::new(program);
    command.args(args);

    if let Some(r) = redirect {
        let file = open_redirect(r)?;
        if r.fd == 2 {
            command.stderr(file);
        } else {
            command.stdout(file);
        }
    }

    command.spawn()
}

/// Print a `Done` notification for each background job that has finished, then
/// drop it from the table. Bash shows these just before the next prompt, after
/// the previous command's own output.
fn report_finished_jobs(jobs: &mut Vec<Job>) {
    let count = jobs.len();
    let mut lines = Vec::new();
    for (i, job) in jobs.iter_mut().enumerate() {
        if matches!(job.child.try_wait(), Ok(Some(_))) {
            lines.push(format_job_line(job.number, job_marker(i, count), "Done", &job.command));
        }
    }
    for line in lines {
        println!("{line}");
    }
    jobs.retain_mut(|job| matches!(job.child.try_wait(), Ok(None)));
}

/// Split a token list on `|` into one word list per pipeline stage.
fn split_pipeline(tokens: Vec<String>) -> Vec<Vec<String>> {
    tokens.split(|tok| tok == "|").map(<[String]>::to_vec).collect()
}

/// What a pipeline stage reads on stdin: the terminal, a previous external
/// command's stdout, or the captured output of a previous builtin (none of our
/// builtins read stdin, so a builtin only ever *produces* piped input).
enum PipeInput {
    Inherit,
    FromExternal(process::ChildStdout),
    FromBuiltin(Vec<u8>),
}

/// The stdout text a builtin produces when run inside a pipeline. `cd`/`exit`
/// would run in a subshell, so they produce nothing and don't affect the shell.
fn builtin_pipeline_output(command: Command, path_var: &OsStr) -> String {
    match command {
        Command::Echo { args } => format!("{}\n", args.join(" ")),
        Command::Pwd => match env::current_dir() {
            Ok(dir) => format!("{}\n", dir.display()),
            Err(_) => String::new(),
        },
        Command::Type { target } => {
            let msg = if BUILTIN_COMMANDS.contains(&target.as_str()) {
                format!("{target} is a shell builtin")
            } else if let Some(path) = find_command_in_path(&target, path_var) {
                format!("{target} is {}", path.display())
            } else {
                format!("{target}: not found")
            };
            format!("{msg}\n")
        }
        _ => String::new(),
    }
}

/// Run a pipeline, wiring each stage's stdout into the next stage's stdin.
/// External stages are spawned as processes; builtin stages run in-process and
/// hand their output to the next stage (or the terminal, if last).
fn run_pipeline(tokens: Vec<String>, path_var: &OsStr) {
    let segments = split_pipeline(tokens);
    let stage_count = segments.len();

    let mut children: Vec<process::Child> = Vec::new();
    let mut input = PipeInput::Inherit;

    for (index, segment) in segments.into_iter().enumerate() {
        let is_last = index + 1 == stage_count;
        let (words, _redirect) = split_redirect(segment);

        match Command::from_words(words) {
            Command::External { program, args } => {
                let mut command = process::Command::new(&program);
                command.args(&args);

                // Feed stdin from the previous stage. A builtin's output is
                // written to the spawned child's stdin after it starts.
                let mut pending = None;
                match input {
                    PipeInput::Inherit => {}
                    PipeInput::FromExternal(stdout) => {
                        command.stdin(stdout);
                    }
                    PipeInput::FromBuiltin(buffer) => {
                        command.stdin(process::Stdio::piped());
                        pending = Some(buffer);
                    }
                }
                if !is_last {
                    command.stdout(process::Stdio::piped());
                }

                match command.spawn() {
                    Ok(mut child) => {
                        if let (Some(buffer), Some(mut stdin)) = (pending, child.stdin.take()) {
                            let _ = stdin.write_all(&buffer);
                            // `stdin` drops here, closing the pipe.
                        }
                        input = match child.stdout.take() {
                            Some(stdout) => PipeInput::FromExternal(stdout),
                            None => PipeInput::Inherit,
                        };
                        children.push(child);
                    }
                    Err(_) => {
                        eprintln!("{program}: command not found");
                        input = PipeInput::Inherit;
                    }
                }
            }
            builtin => {
                // Builtins ignore stdin; dropping `input` closes any upstream
                // pipe so the previous stage stops writing.
                let output = builtin_pipeline_output(builtin, path_var);
                if is_last {
                    print!("{output}");
                    let _ = io::stdout().flush();
                    input = PipeInput::Inherit;
                } else {
                    input = PipeInput::FromBuiltin(output.into_bytes());
                }
            }
        }
    }

    for mut child in children {
        let _ = child.wait();
    }
}

fn check_input(input: &str, path_var: &OsStr, variables: &HashMap<String, String>) -> Action {
    let mut tokens = tokenize(input, variables);

    // A trailing `&` detaches the command, running it in the background.
    let background = tokens.last().is_some_and(|tok| tok == "&");
    if background {
        tokens.pop();
    }

    if tokens.iter().any(|tok| tok == "|") {
        run_pipeline(tokens, path_var);
        return Action::Continue;
    }

    let (words, redirect) = split_redirect(tokens);
    // The command text (without the `&`) is what the `jobs` builtin reports.
    let command_text = words.join(" ");

    match Command::from_words(words) {
        Command::Empty => Action::Continue,

        Command::Cd { path } => {
            // Expand a leading `~` to $HOME (`~` or `~/sub`); leave `~user` alone.
            let target = match path.strip_prefix('~') {
                Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                    format!("{}{rest}", env::var("HOME").unwrap_or_default())
                }
                _ => path.clone(),
            };
            match env::set_current_dir(&target) {
                Ok(()) => Action::Continue,
                Err(_) => Action::Print(format!("cd: {path}: No such file or directory")),
            }
        }

        Command::Exit { code } => Action::Exit(code),

        Command::History { args } => Action::History(args),

        Command::Jobs => Action::Jobs,

        Command::Declare { args } => Action::Declare(args),

        Command::Complete { args } => Action::Complete(args),

        Command::Echo { args } => emit(args.join(" "), &redirect),

        Command::Pwd => match env::current_dir() {
            Ok(dir) => emit(dir.display().to_string(), &redirect),
            Err(e) => Action::Print(format!("pwd: {e}")),
        },

        Command::Type { target } => {
            let msg = if BUILTIN_COMMANDS.contains(&target.as_str()) {
                format!("{target} is a shell builtin")
            } else if let Some(path) = find_command_in_path(&target, path_var) {
                format!("{target} is {}", path.display())
            } else {
                format!("{target}: not found")
            };
            emit(msg, &redirect)
        }

        Command::External { program, args } => {
            if find_command_in_path(&program, path_var).is_none() {
                return Action::Print(format!("{program}: command not found"));
            }
            if background {
                match spawn_background(&program, &args, &redirect) {
                    Ok(child) => Action::Background {
                        child,
                        command: command_text,
                    },
                    Err(e) => Action::Print(format!("{program}: failed to execute: {e}")),
                }
            } else {
                run_external(&program, &args, &redirect);
                Action::Continue
            }
        }
    }
}

/// A background job: its shell-assigned number, the command that launched it
/// (without the trailing `&`), and the running child process.
struct Job {
    number: usize,
    command: String,
    child: process::Child,
}

fn main() {
    let path_var = env::var_os("PATH").expect("PATH is not set");

    // List mode gives readline semantics: complete the longest common prefix,
    // ring the bell when ambiguous, and list all matches on a second TAB.
    let config = Config::builder()
        .completion_type(CompletionType::List)
        .build();
    let mut editor: Editor<ShellHelper, DefaultHistory> =
        Editor::with_config(config).expect("failed to initialize line editor");
    // The completion-spec registry is shared: the `complete` builtin writes it,
    // the helper reads it to run registered completer programs on TAB.
    let completions: CompletionSpecs = Rc::new(RefCell::new(HashMap::new()));
    editor.set_helper(Some(ShellHelper {
        completions: Rc::clone(&completions),
    }));

    // Our own record of entered commands, for the `history` builtin, plus a
    // marker of how many entries have already been persisted (for `history -a`).
    let mut history: Vec<String> = Vec::new();

    // If HISTFILE is set, seed history from it on startup and append this
    // session's new commands back to it on exit (bash-like persistence).
    let histfile = env::var("HISTFILE").ok();
    if let Some(path) = &histfile {
        if let Ok(contents) = fs::read_to_string(path) {
            for entry in read_history_lines(&contents) {
                let _ = editor.add_history_entry(entry.as_str());
                history.push(entry);
            }
        }
    }
    let mut appended_count: usize = history.len();

    // Background jobs launched with a trailing `&`, kept alive here so they
    // keep running and can be reported by the `jobs` builtin.
    let mut jobs: Vec<Job> = Vec::new();

    // Shell variables set via the `declare` builtin.
    let mut variables: HashMap<String, String> = HashMap::new();

    loop {
        match editor.readline("$ ") {
            Ok(line) => {
                if !line.trim().is_empty() {
                    let _ = editor.add_history_entry(line.as_str()); // up/down recall
                    history.push(line.clone());
                }
                match check_input(&line, &path_var, &variables) {
                    Action::Print(value) => println!("{value}"),
                    Action::Background { child, command } => {
                        // Bash assigns the lowest unused number; with a simple
                        // append-only table that is one past the current max.
                        let number = jobs.iter().map(|j| j.number).max().unwrap_or(0) + 1;
                        println!("[{number}] {}", child.id());
                        jobs.push(Job {
                            number,
                            command,
                            child,
                        });
                    }
                    Action::Jobs => {
                        // List every job: a live child (try_wait -> None) is
                        // "Running", an exited one is "Done".
                        let count = jobs.len();
                        for (i, job) in jobs.iter_mut().enumerate() {
                            let running = matches!(job.child.try_wait(), Ok(None));
                            let status = if running { "Running" } else { "Done" };
                            println!(
                                "{}",
                                format_job_line(job.number, job_marker(i, count), status, &job.command)
                            );
                        }
                        // A finished job is reported once, then dropped so the
                        // next `jobs` call no longer lists it (bash behavior).
                        jobs.retain_mut(|job| matches!(job.child.try_wait(), Ok(None)));
                    }
                    Action::Declare(args) => match args.split_first() {
                        // `declare -p VAR...` prints each variable, or reports
                        // it missing.
                        Some((flag, names)) if flag == "-p" => {
                            for name in names {
                                match variables.get(name) {
                                    Some(value) => println!("declare -- {name}=\"{value}\""),
                                    None => println!("declare: {name}: not found"),
                                }
                            }
                        }
                        // `declare NAME=VALUE` assigns, if the name is a valid
                        // identifier.
                        Some((assignment, _)) => {
                            if let Some((name, value)) = assignment.split_once('=') {
                                if is_valid_identifier(name) {
                                    variables.insert(name.to_string(), value.to_string());
                                } else {
                                    println!("declare: `{assignment}': not a valid identifier");
                                }
                            }
                        }
                        None => {}
                    },
                    Action::Complete(args) => match args.split_first() {
                        // `complete -p CMD` prints the registered spec, or an
                        // error if the command has none.
                        Some((flag, rest)) if flag == "-p" => {
                            if let Some(cmd) = rest.first() {
                                match completions.borrow().get(cmd) {
                                    Some(path) => println!("complete -C '{path}' {cmd}"),
                                    None => {
                                        println!("complete: {cmd}: no completion specification")
                                    }
                                }
                            }
                        }
                        // `complete -C PATH CMD` registers a command-based spec.
                        Some((flag, rest)) if flag == "-C" => {
                            if let [path, cmd] = rest {
                                completions.borrow_mut().insert(cmd.clone(), path.clone());
                            }
                        }
                        // `complete -r CMD` removes a command's spec.
                        Some((flag, rest)) if flag == "-r" => {
                            if let Some(cmd) = rest.first() {
                                completions.borrow_mut().remove(cmd);
                            }
                        }
                        _ => {}
                    },
                    Action::Continue => {}
                    Action::Exit(code) => {
                        if let Some(path) = &histfile {
                            append_history_file(path, &history[appended_count..]);
                        }
                        process::exit(code);
                    }
                    Action::History(args) => match args.first().map(String::as_str) {
                        Some("-r") => {
                            if let Some(path) = args.get(1) {
                                if let Ok(contents) = fs::read_to_string(path) {
                                    for entry in read_history_lines(&contents) {
                                        let _ = editor.add_history_entry(entry.as_str());
                                        history.push(entry);
                                    }
                                }
                            }
                        }
                        Some("-w") => {
                            if let Some(path) = args.get(1) {
                                let _ = fs::write(path, history_file_contents(&history));
                                appended_count = history.len();
                            }
                        }
                        Some("-a") => {
                            if let Some(path) = args.get(1) {
                                append_history_file(path, &history[appended_count..]);
                                appended_count = history.len();
                            }
                        }
                        _ => {
                            for entry in format_history(&history, &args) {
                                println!("{entry}");
                            }
                        }
                    },
                }
                // Before showing the next prompt, announce any background jobs
                // that finished while the last command ran.
                report_finished_jobs(&mut jobs);
            }
            Err(ReadlineError::Interrupted) => {} // Ctrl-C: start a fresh line
            Err(ReadlineError::Eof) => {
                // Ctrl-D: persist this session's new commands before leaving.
                if let Some(path) = &histfile {
                    append_history_file(path, &history[appended_count..]);
                }
                break;
            }
            Err(e) => {
                eprintln!("error: {e}");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;
    use std::ffi::OsStr;

    // Shims shadowing the real functions so existing tests (which don't exercise
    // variable expansion) can keep calling them without a variables argument.
    fn tokenize(input: &str) -> Vec<String> {
        super::tokenize(input, &HashMap::new())
    }
    fn check_input(input: &str, path_var: &OsStr) -> Action {
        super::check_input(input, path_var, &HashMap::new())
    }

    #[test]
    fn expands_variables_respecting_single_quotes() {
        let mut vars = HashMap::new();
        vars.insert("NAME".to_string(), "world".to_string());
        // Bare, braced, embedded, single-quoted (literal), and unset cases.
        assert_eq!(
            super::tokenize("echo $NAME ${NAME} a_$NAME '$NAME' ${missing}", &vars),
            vec!["echo", "world", "world", "a_world", "$NAME"]
        );
        // A bare unset variable drops the word entirely.
        assert_eq!(
            super::tokenize("echo ${missing} end", &vars),
            vec!["echo", "end"]
        );
    }

    #[test]
    fn echo_command() {
        let out = check_input("echo hello\n", OsStr::new("")).printed().unwrap();
        assert_eq!(out, "hello");
    }

    #[test]
    fn echo_single_quotes() {
        let out = check_input("echo 'test script'\n", OsStr::new(""))
            .printed()
            .unwrap();
        assert_eq!(out, "test script");
    }

    #[test]
    fn single_quotes_preserve_inner_spaces() {
        // Spaces inside quotes are literal; unquoted runs of spaces collapse.
        let out = check_input("echo 'hello   world'   end\n", OsStr::new(""))
            .printed()
            .unwrap();
        assert_eq!(out, "hello   world end");
    }

    #[test]
    fn echo_double_quotes() {
        let out = check_input("echo \"hello test\"\n", OsStr::new(""))
            .printed()
            .unwrap();
        assert_eq!(out, "hello test");
    }

    #[test]
    fn double_quotes_preserve_spaces_and_inner_single_quote() {
        let out = check_input("echo \"quz  it's\"  bar\n", OsStr::new(""))
            .printed()
            .unwrap();
        assert_eq!(out, "quz  it's bar");
    }

    #[test]
    fn adjacent_quoted_segments_join() {
        let out = check_input("echo 'foo''bar'\n", OsStr::new(""))
            .printed()
            .unwrap();
        assert_eq!(out, "foobar");
    }

    #[test]
    fn backslash_in_double_escapes_backslash() {
        // Inside "...": \\ -> \, while single quotes stay literal.
        let out = check_input("echo \"script'hello'\\\\'world\"\n", OsStr::new(""))
            .printed()
            .unwrap();
        assert_eq!(out, "script'hello'\\'world");
    }

    #[test]
    fn backslash_in_double_escapes_quote() {
        // Inside "...": \" -> a literal double quote.
        let out = check_input("echo \"a\\\"b\"\n", OsStr::new(""))
            .printed()
            .unwrap();
        assert_eq!(out, "a\"b");
    }

    #[test]
    fn backslash_in_double_kept_before_other_char() {
        // Inside "...": \z is not an escape, so the backslash is kept.
        let out = check_input("echo \"a\\zb\"\n", OsStr::new(""))
            .printed()
            .unwrap();
        assert_eq!(out, "a\\zb");
    }

    #[test]
    fn backslash_escapes_space() {
        // `a\ b` is a single token "a b"; backslash makes the space literal.
        let out = check_input("echo a\\ b\n", OsStr::new(""))
            .printed()
            .unwrap();
        assert_eq!(out, "a b");
    }

    #[test]
    fn backslash_escapes_quote() {
        // `\'` is a literal apostrophe, not the start of a quoted span.
        let out = check_input("echo world\\'s\n", OsStr::new(""))
            .printed()
            .unwrap();
        assert_eq!(out, "world's");
    }

    #[test]
    fn tokenize_escaped_space_is_single_token() {
        assert_eq!(tokenize("a\\ b"), vec!["a b"]);
    }

    #[test]
    fn tokenize_quoted_arg_is_single_token() {
        assert_eq!(
            tokenize("cat '/tmp/ant/f   2' '/tmp/ant/f   35'"),
            vec!["cat", "/tmp/ant/f   2", "/tmp/ant/f   35"]
        );
    }

    #[test]
    fn split_redirect_extracts_target() {
        let (words, redirect) = split_redirect(tokenize("ls -1 /tmp > out.md"));
        assert_eq!(words, vec!["ls", "-1", "/tmp"]);
        assert_eq!(redirect.unwrap().path, "out.md");
    }

    #[test]
    fn split_redirect_handles_fd1() {
        let (words, redirect) = split_redirect(tokenize("echo hi 1> out"));
        assert_eq!(words, vec!["echo", "hi"]);
        assert_eq!(redirect.unwrap().path, "out");
    }

    #[test]
    fn split_redirect_handles_stderr() {
        let (words, redirect) = split_redirect(tokenize("ls nonexistent 2> err.log"));
        assert_eq!(words, vec!["ls", "nonexistent"]);
        let r = redirect.unwrap();
        assert_eq!(r.fd, 2);
        assert_eq!(r.path, "err.log");
    }

    #[test]
    fn split_redirect_handles_append_stdout() {
        let (words, redirect) = split_redirect(tokenize("ls /tmp >> out.md"));
        assert_eq!(words, vec!["ls", "/tmp"]);
        let r = redirect.unwrap();
        assert_eq!(r.fd, 1);
        assert!(r.append);
        assert_eq!(r.path, "out.md");
    }

    #[test]
    fn split_redirect_handles_append_stderr() {
        let (words, redirect) = split_redirect(tokenize("ls x 2>> err.log"));
        assert_eq!(words, vec!["ls", "x"]);
        let r = redirect.unwrap();
        assert_eq!(r.fd, 2);
        assert!(r.append);
        assert_eq!(r.path, "err.log");
    }

    #[test]
    fn echo_append_accumulates() {
        let path = env::temp_dir().join("ccsh_test_append.txt");
        let _ = fs::remove_file(&path);
        let p = path.display();

        check_input(&format!("echo first >> {p}\n"), OsStr::new(""));
        check_input(&format!("echo second >> {p}\n"), OsStr::new(""));

        assert_eq!(fs::read_to_string(&path).unwrap(), "first\nsecond\n");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn echo_stderr_redirect_keeps_stdout_and_creates_empty_file() {
        let path = env::temp_dir().join("ccsh_test_echo_stderr_redirect.txt");
        let _ = fs::remove_file(&path);

        let input = format!("echo hello 2> {}\n", path.display());
        let out = check_input(&input, OsStr::new("")).printed().unwrap();

        assert_eq!(out, "hello"); // stdout still goes to the terminal
        assert_eq!(fs::read_to_string(&path).unwrap(), ""); // file created, empty
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn echo_redirect_writes_file() {
        let path = env::temp_dir().join("ccsh_test_echo_redirect.txt");
        let _ = fs::remove_file(&path);

        let input = format!("echo hello world > {}\n", path.display());
        let action = check_input(&input, OsStr::new(""));

        assert!(matches!(action, Action::Continue));
        assert_eq!(fs::read_to_string(&path).unwrap(), "hello world\n");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn completes_builtin_with_trailing_space() {
        assert_eq!(builtin_completions("ech"), vec!["echo "]);
        assert_eq!(builtin_completions("ex"), vec!["exit "]);
    }

    #[test]
    fn completes_nothing_for_unknown_prefix() {
        assert!(builtin_completions("xyz").is_empty());
    }

    #[test]
    fn completes_executable_from_path() {
        // Build an isolated PATH dir with one executable and one plain file.
        let dir = env::temp_dir().join("ccsh_test_exe_completion");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("custom_exe_42");
        fs::write(&exe, b"#!/bin/sh\n").unwrap();
        fs::write(dir.join("custom_data"), b"x").unwrap(); // not executable
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let out = executable_completions("custom", dir.as_os_str());
        assert_eq!(out, vec!["custom_exe_42 "]); // only the executable

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn completes_filename_in_dir_and_nested_dir() {
        // Absolute-path words let us assert deterministically without touching
        // the process-global cwd.
        let dir = env::temp_dir().join("ccsh_test_filename_completion");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("grape-51.txt"), b"x").unwrap();
        fs::write(dir.join("other.txt"), b"x").unwrap();
        fs::write(dir.join("sub").join("berry-9.txt"), b"x").unwrap();
        let base = dir.to_string_lossy();

        // Single match in a directory: only the match, with a trailing space.
        let out = filename_completions(&format!("{base}/grape-"));
        assert_eq!(out, vec![format!("{base}/grape-51.txt ")]);

        // Nested completion keeps the directory prefix in the replacement.
        let out = filename_completions(&format!("{base}/sub/berry-"));
        assert_eq!(out, vec![format!("{base}/sub/berry-9.txt ")]);

        // A directory completes with a trailing slash, not a space, so
        // completion can continue into it.
        let out = filename_completions(&format!("{base}/su"));
        assert_eq!(out, vec![format!("{base}/sub/")]);

        // Empty fragment inside a directory lists its entries (step-in case).
        let out = filename_completions(&format!("{base}/sub/"));
        assert_eq!(out, vec![format!("{base}/sub/berry-9.txt ")]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn split_pipeline_separates_stages() {
        assert_eq!(
            split_pipeline(tokenize("cat /tmp/file | wc -l")),
            vec![
                vec!["cat".to_string(), "/tmp/file".to_string()],
                vec!["wc".to_string(), "-l".to_string()],
            ]
        );
    }

    #[test]
    fn split_pipeline_single_command_is_one_stage() {
        assert_eq!(split_pipeline(tokenize("ls -1")).len(), 1);
    }

    #[test]
    fn pipeline_builtin_output_for_type() {
        let cmd = Command::from_words(vec!["type".to_string(), "exit".to_string()]);
        assert_eq!(
            builtin_pipeline_output(cmd, OsStr::new("")),
            "exit is a shell builtin\n"
        );
    }

    #[test]
    fn pipeline_builtin_output_for_echo() {
        let cmd = Command::from_words(vec![
            "echo".to_string(),
            "hi".to_string(),
            "there".to_string(),
        ]);
        assert_eq!(builtin_pipeline_output(cmd, OsStr::new("")), "hi there\n");
    }

    #[test]
    fn exit_command() {
        let action = check_input("exit\n", OsStr::new(""));
        assert!(matches!(action, Action::Exit(0)));
    }

    #[test]
    fn exit_with_code() {
        let action = check_input("exit 42\n", OsStr::new(""));
        assert!(matches!(action, Action::Exit(42)));
    }

    #[test]
    fn type_history_is_builtin() {
        let out = check_input("type history\n", OsStr::new(""))
            .printed()
            .unwrap();
        assert_eq!(out, "history is a shell builtin");
    }

    #[test]
    fn history_command_parses_to_history_action() {
        assert!(matches!(
            check_input("history\n", OsStr::new("")),
            Action::History(_)
        ));
    }

    #[test]
    fn history_format_numbers_entries() {
        let h = vec!["echo a".to_string(), "pwd".to_string()];
        assert_eq!(
            format_history(&h, &[]),
            vec!["    1  echo a", "    2  pwd"]
        );
    }

    #[test]
    fn history_file_contents_one_per_line() {
        let entries = vec!["echo a".to_string(), "pwd".to_string()];
        assert_eq!(history_file_contents(&entries), "echo a\npwd\n");
    }

    #[test]
    fn read_history_lines_skips_blanks() {
        let contents = "echo pineapple banana\necho apple pineapple\n\n";
        assert_eq!(
            read_history_lines(contents),
            vec!["echo pineapple banana", "echo apple pineapple"]
        );
    }

    #[test]
    fn history_format_limits_to_last_n() {
        let h = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        assert_eq!(
            format_history(&h, &["2".to_string()]),
            vec!["    2  b", "    3  c"]
        );
    }

    #[test]
    fn pwd_command() {
        let expected = env::current_dir().unwrap().display().to_string();
        let out = check_input("pwd\n", OsStr::new("")).printed().unwrap();
        assert_eq!(out, expected);
    }

    #[test]
    fn cd_nonexistent_path() {
        // A missing directory must not change the cwd (keeps this test safe to
        // run in parallel with pwd_command) and reports the standard error.
        let out = check_input("cd /no/such/dir/xyz123\n", OsStr::new(""))
            .printed()
            .unwrap();
        assert_eq!(out, "cd: /no/such/dir/xyz123: No such file or directory");
    }

    #[test]
    fn jobs_builtin_parses_to_jobs_action() {
        // `main` owns the job table; with none tracked it prints nothing.
        let action = check_input("jobs\n", OsStr::new(""));
        assert!(matches!(action, Action::Jobs));
    }

    #[test]
    fn format_job_line_matches_bash_running_format() {
        // Running current job carries the `+` marker and a trailing ` &`.
        let line = format_job_line(1, '+', "Running", "sleep 100");
        assert_eq!(line, "[1]+  Running                 sleep 100 &");
        // A finished job has no trailing ampersand.
        let done = format_job_line(2, '-', "Done", "echo hi");
        assert_eq!(done, "[2]-  Done                 echo hi");
    }

    #[test]
    fn ampersand_launches_background_job() {
        // Needs a real PATH so `sleep` resolves; skip if it is somehow absent.
        let path = env::var_os("PATH").unwrap_or_default();
        if find_command_in_path("sleep", &path).is_none() {
            return;
        }
        match check_input("sleep 30 &\n", &path) {
            Action::Background { mut child, command } => {
                assert_eq!(command, "sleep 30");
                let _ = child.kill();
                let _ = child.wait();
            }
            _ => panic!("expected a background job action"),
        }
    }

    #[test]
    fn programmable_completions_runs_registered_completer() {
        // A completer that prints one candidate; we should get it back with a
        // trailing space, matching bash's `-C` completion behavior.
        let dir = env::temp_dir().join("ccsh_test_completer");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let completer = dir.join("comp.sh");
        fs::write(&completer, b"#!/bin/sh\necho clone\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&completer, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let out =
            programmable_completions(completer.to_str().unwrap(), "git ", 4, "git", "", "git");
        assert_eq!(out, vec!["clone "]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn valid_identifiers_follow_shell_rules() {
        assert!(is_valid_identifier("foo"));
        assert!(is_valid_identifier("_foo"));
        assert!(is_valid_identifier("f00_bar"));
        assert!(!is_valid_identifier("3foo")); // leading digit
        assert!(!is_valid_identifier("foo-bar")); // hyphen
        assert!(!is_valid_identifier("")); // empty
    }

    #[rstest]
    #[case::cd_cmd("cd")]
    #[case::complete_cmd("complete")]
    #[case::declare_cmd("declare")]
    #[case::echo_cmd("echo")]
    #[case::exit_cmd("exit")]
    #[case::jobs_cmd("jobs")]
    #[case::pwd_cmd("pwd")]
    #[case::type_cmd("type")]
    fn builtin_command(#[case] cmd: &str) {
        let input: String = format!("type {}\n", cmd);

        let out = check_input(&input, OsStr::new("")).printed().unwrap();

        assert_eq!(out, format!("{} is a shell builtin", cmd));
    }

    #[test]
    fn executable() {
        let path_var = env::var_os("PATH").expect("PATH is not set");
        let expected = find_command_in_path("ls", &path_var).expect("ls should be on PATH");

        let out = check_input("type ls\n", &path_var).printed().unwrap();
        assert_eq!(out, format!("ls is {}", expected.display()));
    }

    #[test]
    fn unknown_command() {
        let out = check_input("doesnotexist\n", OsStr::new(""))
            .printed()
            .unwrap();
        assert_eq!(out, "doesnotexist: command not found");
    }
}
