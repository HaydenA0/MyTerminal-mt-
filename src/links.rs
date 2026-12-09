//! Ctrl+click to open what's under the mouse: URLs in the browser, and paths (also
//! `file:line:col` from compiler errors) in nvim, in a new tmux window.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub enum Target {
    Url(String),
    File { path: String, line: Option<u32>, col: Option<u32> },
}

/// A link found on a row: the cells it covers and what it points to.
pub struct Link {
    pub start: usize,
    pub end: usize, // exclusive
    pub target: Target,
}

/// Find the URL or path that the character at `col` is part of. `row` has one char per
/// cell (' ' for empty cells).
pub fn find(row: &[char], col: usize) -> Option<Link> {
    let stops = |c: char| c.is_whitespace() || "\"'`<>│".contains(c);
    if row.get(col).is_none_or(|&c| stops(c)) {
        return None;
    }
    // The whole "word" around the click, minus punctuation that's usually not part of it
    let mut start = (0..col).rev().take_while(|&i| !stops(row[i])).last().unwrap_or(col);
    let mut end = (col..row.len()).take_while(|&i| !stops(row[i])).last()? + 1;
    while start < end && "([{".contains(row[start]) {
        start += 1;
    }
    while end > start && ".,;:!?)]}".contains(row[end - 1]) {
        end -= 1;
    }
    if !(start..end).contains(&col) {
        return None;
    }
    let text: String = row[start..end].iter().collect();
    let target = classify(&text)?;
    Some(Link { start, end, target })
}

fn classify(text: &str) -> Option<Target> {
    if ["http://", "https://", "file://", "ftp://"].iter().any(|p| text.starts_with(p)) {
        return Some(Target::Url(text.to_string()));
    }
    if text.starts_with("www.") {
        return Some(Target::Url(format!("https://{text}")));
    }
    // path, path:line or path:line:col
    let mut parts = text.splitn(3, ':');
    let path = parts.next()?.to_string();
    let line = parts.next().and_then(|n| n.parse().ok());
    let col = parts.next().and_then(|n| n.parse().ok());
    // Only things that look like paths: a slash, a ~, or a file extension (with a letter,
    // so version numbers like 1.2 aren't links)
    let looks_like_path = path.contains('/') || path.starts_with('~') || path.rsplit_once('.').is_some_and(|(name, ext)| {
        !name.is_empty() && ext.chars().all(|c| c.is_ascii_alphanumeric()) && ext.chars().any(|c| c.is_ascii_alphabetic())
    });
    looks_like_path.then_some(Target::File { path, line, col })
}

/// Open a link. `fg_pid` is the terminal's foreground process (to resolve relative paths).
pub fn open(target: &Target, fg_pid: Option<i32>) {
    match target {
        Target::Url(url) => spawn(Command::new("xdg-open").arg(url)),
        Target::File { path, line, col } => {
            let in_tmux = fg_pid.is_some_and(|pid| process_name(pid).starts_with("tmux"));
            let Some(path) = resolve(path, fg_pid, in_tmux) else { return };
            if !in_tmux {
                return spawn(Command::new("xdg-open").arg(&path));
            }
            // Open it in a new tmux window, in the file's directory
            let dir = if path.is_dir() { path.clone() } else { path.parent().unwrap_or(Path::new("/")).to_path_buf() };
            let mut cmd = Command::new("tmux");
            cmd.arg("new-window").arg("-c").arg(&dir);
            if !path.is_dir() {
                cmd.arg("nvim");
                match (line, col) {
                    (Some(line), Some(col)) => cmd.arg(format!("+call cursor({line},{col})")),
                    (Some(line), None) => cmd.arg(format!("+{line}")),
                    _ => &mut cmd,
                };
                cmd.arg(&path);
            }
            spawn(&mut cmd);
        }
    }
}

/// Turn a path from the screen into an existing absolute path.
fn resolve(path: &str, fg_pid: Option<i32>, in_tmux: bool) -> Option<PathBuf> {
    let path = match path.strip_prefix("~") {
        Some(rest) => PathBuf::from(std::env::var("HOME").ok()? + rest),
        None => PathBuf::from(path),
    };
    let path = if path.is_absolute() { path } else { cwd(fg_pid?, in_tmux)?.join(path) };
    path.exists().then_some(path)
}

/// The directory the program on screen is in. Inside tmux that's the active pane's
/// directory (tmux itself never changes directory).
fn cwd(fg_pid: i32, in_tmux: bool) -> Option<PathBuf> {
    if in_tmux {
        let out = Command::new("tmux").args(["display-message", "-p", "#{pane_current_path}"]).output().ok()?;
        let dir = String::from_utf8(out.stdout).ok()?;
        return Some(PathBuf::from(dir.trim()));
    }
    std::fs::read_link(format!("/proc/{fg_pid}/cwd")).ok()
}

fn process_name(pid: i32) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default().trim().to_string()
}

/// Start a program without waiting for it (and reap it when it exits).
fn spawn(cmd: &mut Command) {
    if let Ok(mut child) = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
        std::thread::spawn(move || child.wait());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The link text found when clicking at the first occurrence of `at` in `row`.
    fn found(row: &str, at: &str) -> Option<String> {
        let chars: Vec<char> = row.chars().collect();
        let col = row[..row.find(at).unwrap()].chars().count();
        find(&chars, col).map(|link| chars[link.start..link.end].iter().collect())
    }

    #[test]
    fn finds_links() {
        assert_eq!(found("see https://example.com/a?b=1.", "example").as_deref(), Some("https://example.com/a?b=1"));
        assert_eq!(found("(www.rust-lang.org)", "rust").as_deref(), Some("www.rust-lang.org"));
        assert_eq!(found("error: src/main.rs:42:7: oops", "main").as_deref(), Some("src/main.rs:42:7"));
        assert_eq!(found("open ~/notes/todo.md now", "todo").as_deref(), Some("~/notes/todo.md"));
        assert_eq!(found("hello world", "world"), None);
        assert_eq!(found("version 1.2", "1.2"), None);
    }

    #[test]
    fn parses_line_and_col() {
        let chars: Vec<char> = "src/main.rs:42:7".chars().collect();
        match find(&chars, 0).unwrap().target {
            Target::File { path, line, col } => assert_eq!((path.as_str(), line, col), ("src/main.rs", Some(42), Some(7))),
            Target::Url(_) => panic!("expected a file"),
        }
    }
}
