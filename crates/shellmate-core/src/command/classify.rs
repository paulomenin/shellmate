//! The risk classifier. It can only make things stricter: `Safe` approves nothing by itself.

use super::parse::parse_strict;
use super::tables::*;

pub use shellmate_api::Risk;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Nothing known to be dangerous. Approves nothing by itself.
    Safe,
    /// Must not run without a human decision.
    Unsafe,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assessment {
    pub verdict: Verdict,
    pub risk: Risk,
    /// Set when the line is not a simple command (pipes, redirects, substitutions...): why, in words. This is a
    /// fact about the shape of the line, kept apart from `reasons` so that nobody has to match on its wording.
    pub not_simple: Option<String>,
    /// What looks dangerous in the line.
    pub reasons: Vec<String>,
}

impl Assessment {
    fn safe() -> Self {
        Self {
            verdict: Verdict::Safe,
            risk: Risk::Low,
            not_simple: None,
            reasons: Vec::new(),
        }
    }
    /// Everything that makes the line unsafe to run for the model: its shape first, then what looks dangerous.
    /// Approval prompts and `exec` gating show all of it.
    pub fn all_reasons(&self) -> Vec<String> {
        self.not_simple
            .iter()
            .chain(&self.reasons)
            .cloned()
            .collect()
    }
    /// The risk of a line the user will read and run themselves. Being complex matters for gating a command
    /// the model asked to run, not for judging a line the user sees, so a line that is only complex is low risk.
    pub fn line_risk(&self) -> Risk {
        if self.reasons.is_empty() {
            Risk::Low
        } else {
            self.risk
        }
    }
    fn complex(&mut self, why: impl Into<String>) {
        self.verdict = Verdict::Unsafe;
        self.risk = self.risk.max(Risk::Medium);
        self.not_simple = Some(format!("not a simple command: {}", why.into()));
    }
    fn flag(&mut self, risk: Risk, reason: impl Into<String>) {
        self.verdict = Verdict::Unsafe;
        self.risk = self.risk.max(risk);
        self.reasons.push(reason.into());
    }
}

fn base(program: &str) -> &str {
    program.rsplit('/').next().unwrap_or(program)
}

/// Rate a command line. Complex lines (pipes, redirects, substitutions...) are unsafe by definition; the
/// words in them are still looked at so the reasons say what is dangerous.
pub fn classify(text: &str) -> Assessment {
    let mut a = Assessment::safe();
    match parse_strict(text) {
        Ok(argv) => classify_argv(&argv, &mut a),
        Err(why) => {
            a.complex(why.describe());
            // Look at every word anyway, split on anything that is not part of a word.
            let words: Vec<String> = text
                .split(|c: char| !(c.is_ascii_alphanumeric() || "_./-".contains(c)))
                .filter(|w| !w.is_empty())
                .map(str::to_string)
                .collect();
            for w in &words {
                let b = base(w);
                if FILE_DESTROYERS.contains(&b)
                    || PRIVILEGE.contains(&b)
                    || PROCESS_CONTROL.contains(&b)
                {
                    a.flag(Risk::High, format!("contains `{b}`"));
                }
            }
            sensitive_paths(&words, &mut a);
        }
    }
    a.reasons.dedup();
    a
}

/// Why `path` looks like credentials, if it does. `rel` is the part below the directory the user opened up
/// (names are checked there, so a project that happens to be called `secrets-app` is not blocked); location
/// patterns (those starting with `/`, like `/.ssh`) are also checked against the whole `full` path.
pub fn sensitive_reason(rel: &str, full: &str) -> Option<&'static str> {
    let rel = format!("/{}", rel.trim_start_matches('/').to_ascii_lowercase());
    let full = format!("/{}", full.trim_start_matches('/').to_ascii_lowercase());
    SENSITIVE
        .iter()
        .find(|s| rel.contains(**s) || (s.starts_with('/') && full.contains(**s)))
        .copied()
}

fn sensitive_paths(words: &[String], a: &mut Assessment) {
    for w in words {
        let lower = format!("/{}", w.to_ascii_lowercase());
        if SENSITIVE.iter().any(|s| lower.contains(s)) {
            a.flag(Risk::High, format!("touches a sensitive path: {w}"));
        }
    }
}

fn classify_argv(argv: &[String], a: &mut Assessment) {
    let prog = base(&argv[0]);
    let args = &argv[1..];
    flag_by_program(prog, a);
    flag_by_arguments(prog, args, a);
    // Redirect-free file readers are fine, but credentials are not.
    let mut words: Vec<String> = argv.to_vec();
    words.extend(
        argv.iter()
            .filter_map(|w| w.split_once('=').map(|(_, v)| v.to_string())),
    );
    sensitive_paths(&words, a);
}

/// Programs that are risky by what they are, whatever their arguments (after the file destroyers).
const RISKY_PROGRAMS: &[(&[&str], Risk, &str)] = &[
    (
        PRIVILEGE,
        Risk::High,
        "runs commands with elevated privileges",
    ),
    (PROCESS_CONTROL, Risk::High, "stops processes or the system"),
    (RUNNERS, Risk::High, "runs other programs or arbitrary code"),
    (
        NETWORK,
        Risk::Medium,
        "sends or fetches data over the network",
    ),
];

fn flag_by_program(prog: &str, a: &mut Assessment) {
    if FILE_DESTROYERS.contains(&prog) || prog.starts_with("mkfs") {
        a.flag(Risk::High, format!("`{prog}` modifies or destroys files"));
    }
    for (list, risk, what) in RISKY_PROGRAMS {
        if list.contains(&prog) {
            a.flag(*risk, format!("`{prog}` {what}"));
        }
    }
}

/// Programs that are risky only with some arguments.
fn flag_by_arguments(prog: &str, args: &[String], a: &mut Assessment) {
    match prog {
        "systemctl" | "service" | "loginctl" | "machinectl" => classify_service(prog, args, a),
        "find" if any_arg(args, is_find_action) => a.flag(
            Risk::High,
            "`find` with an action that runs programs or changes files",
        ),
        "sed" if any_arg(args, is_sed_in_place) => a.flag(Risk::High, "`sed -i` edits files"),
        "sed" if any_arg(args, is_sed_script_action) => {
            a.flag(Risk::Medium, "`sed` script may run commands or write files")
        }
        "git" => classify_git(args, a),
        "man" if any_arg(args, is_risky_man_arg) => {
            a.flag(Risk::High, "`man` option or path can run programs")
        }
        "pacman" | "yay" | "paru" => classify_pacman(prog, args, a),
        p if PACKAGE_MANAGERS.contains(&p) => {
            if any_arg(args, |x| PACKAGE_MUTATIONS.contains(&x)) {
                a.flag(
                    Risk::High,
                    format!("`{p}` may install, remove or run packages"),
                );
            }
        }
        "ln" if any_arg(args, |x| x.starts_with('-') && x.contains('f')) => {
            a.flag(Risk::High, "`ln -f` overwrites files")
        }
        "tar" => {
            if tar_writes(args) {
                a.flag(Risk::Medium, "`tar` creates or changes files");
            }
        }
        "tee" | "touch" | "mkdir" | "mkfifo" | "mknod" | "patch" | "ex" | "vi" | "vim" | "nvim"
        | "nano" | "emacs" | "ed" | "sponge" | "split" | "csplit" | "rename" | "mmv" | "unzip"
        | "zip" | "gzip" | "gunzip" | "bzip2" | "xz" | "7z" | "cpio" | "ar" => {
            a.flag(Risk::Medium, format!("`{prog}` creates or changes files"));
        }
        _ => {}
    }
}

fn any_arg(args: &[String], pred: impl Fn(&str) -> bool) -> bool {
    args.iter().any(|x| pred(x))
}

/// The first argument that is not an option (the verb or subcommand).
fn first_word(args: &[String]) -> Option<&str> {
    args.iter()
        .find(|x| !x.starts_with('-'))
        .map(String::as_str)
}

fn classify_service(prog: &str, args: &[String], a: &mut Assessment) {
    let ok = match prog {
        "service" => args.get(1).is_some_and(|v| v == "status"),
        _ => first_word(args).is_some_and(|v| SERVICE_READS.contains(&v)) || args.is_empty(),
    };
    if !ok {
        a.flag(
            Risk::High,
            format!("`{prog}` may change services or the system"),
        );
    }
}

fn is_find_action(x: &str) -> bool {
    matches!(
        x,
        "-exec" | "-execdir" | "-ok" | "-okdir" | "-delete" | "-fprint" | "-fprintf" | "-fls"
    )
}

fn is_sed_in_place(x: &str) -> bool {
    x == "-i" || x.starts_with("-i") || x.starts_with("--in-place")
}

fn is_sed_script_action(x: &str) -> bool {
    x.contains(";e")
        || x.starts_with('e')
        || x.contains("/e")
        || x.starts_with('w')
        || x.contains(";w")
}

fn is_risky_man_arg(x: &str) -> bool {
    x.starts_with('-') && x != "-k" && x != "-f" || x.contains('/')
}

fn classify_git(args: &[String], a: &mut Assessment) {
    if any_arg(args, is_git_program_option) {
        a.flag(Risk::High, "`git -c` can run arbitrary programs");
    }
    let Some(sub) = first_word(args).filter(|s| GIT_CHANGES.contains(s)) else {
        return;
    };
    if !is_git_listing(sub, args) {
        a.flag(
            Risk::Medium,
            format!("`git {sub}` changes the repository or fetches data"),
        );
    }
}

fn is_git_program_option(x: &str) -> bool {
    x == "-c" || x.starts_with("--exec-path") || x == "--git-dir" || x.starts_with("--config-env")
}

/// The read-only forms of subcommands that otherwise change things: `git branch`, `git remote`,
/// `git stash list`.
fn is_git_listing(sub: &str, args: &[String]) -> bool {
    match sub {
        "branch" | "remote" => args.len() == 1,
        "stash" => args.get(1).is_some_and(|x| x == "list"),
        _ => false,
    }
}

fn classify_pacman(prog: &str, args: &[String], a: &mut Assessment) {
    let first = args.first().map(String::as_str).unwrap_or("");
    let read_only = first.starts_with("-Q") || PACMAN_READS.contains(&first);
    if !read_only {
        a.flag(
            Risk::High,
            format!("`{prog}` may install, remove or upgrade packages"),
        );
    }
}

fn tar_writes(args: &[String]) -> bool {
    let writing_mode = |x: &str| x.chars().any(|c| "xcrud".contains(c));
    any_arg(args, |x| {
        (x.starts_with('-') && !x.starts_with("--") && writing_mode(x))
            || TAR_WRITE_OPTIONS.contains(&x)
    }) || args
        .first()
        .is_some_and(|x| !x.starts_with('-') && writing_mode(x))
}
