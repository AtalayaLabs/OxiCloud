//! PDF text extraction in a child process of the own binary.
//!
//! `pdf_extract` inflates streams without a limit and recurses through form
//! XObjects without one, so a tiny PDF can exhaust memory or overflow the
//! stack. Neither is a panic: both kill the process, here only the child.
//!
//! The document goes in over stdin. Exit code 0 means stdout is the text,
//! [`EXIT_FAILED`] means it is the reason there is none.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use super::text_extractor::{self, ExtractedText};

/// First argument that turns the binary into the extractor (`main.rs`).
pub const CHILD_ARG: &str = "__extract-pdf";

const EXIT_FAILED: i32 = 1;
const TIMEOUT: Duration = Duration::from_secs(60);
/// What the child may allocate on top of what it starts with (Linux only).
#[cfg(target_os = "linux")]
const MAX_CHILD_BYTES: u64 = 1024 * 1024 * 1024;

pub async fn extract(bytes: &[u8], max_text_bytes: usize) -> ExtractedText {
    match own_exe() {
        Ok(exe) => extract_with(&exe, bytes, max_text_bytes, TIMEOUT).await,
        Err(e) => ExtractedText::Interrupted(format!("pdf: own executable not found: {e}")),
    }
}

/// On Linux through `/proc`, which still is this very binary after an upgrade
/// replaced the file under the running server.
fn own_exe() -> std::io::Result<PathBuf> {
    if cfg!(target_os = "linux") {
        Ok(PathBuf::from("/proc/self/exe"))
    } else {
        std::env::current_exe()
    }
}

/// [`extract`] with the executable and the timeout given, for tests: there
/// the current executable is the test harness.
pub async fn extract_with(
    exe: &Path,
    bytes: &[u8],
    max_text_bytes: usize,
    timeout: Duration,
) -> ExtractedText {
    let spawned = Command::new(exe)
        .arg(CHILD_ARG)
        .arg(max_text_bytes.to_string())
        // The server's environment holds its secrets.
        .env_clear()
        // In KiB. The default of 1 GiB would count against the memory limit.
        .env("MIMALLOC_ARENA_RESERVE", "131072")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) => return ExtractedText::Interrupted(format!("pdf: extractor not started: {e}")),
    };

    let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
    let run = async {
        if let Some(mut stdin) = stdin {
            // Fails when the child died early, which its status then tells.
            let _ = stdin.write_all(bytes).await;
            let _ = stdin.shutdown().await;
        }
        let mut out = Vec::new();
        if let Some(stdout) = stdout {
            let mut capped = stdout.take(max_text_bytes as u64);
            capped.read_to_end(&mut out).await?;
        }
        std::io::Result::Ok((child.wait().await?, out))
    };
    let (status, out) = match tokio::time::timeout(timeout, run).await {
        Ok(Ok(done)) => done,
        Ok(Err(e)) => return ExtractedText::Interrupted(format!("pdf: extractor lost: {e}")),
        Err(_) => return ExtractedText::Failed("pdf: extractor timed out".to_owned()),
    };

    // A service stop signals the whole process group; not the document's fault.
    #[cfg(unix)]
    if let Some(2 | 15) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return ExtractedText::Interrupted("pdf: extractor was stopped".to_owned());
    }

    let out = String::from_utf8_lossy(&out).into_owned();
    match status.code() {
        Some(0) if out.is_empty() => ExtractedText::Empty,
        Some(0) => ExtractedText::Text(out),
        Some(EXIT_FAILED) => ExtractedText::Failed(out),
        _ => ExtractedText::Failed(format!("pdf: extractor died ({status})")),
    }
}

/// The child's whole life. `main` calls this before it reads any
/// configuration; the result is the exit code.
pub fn run_child() -> i32 {
    // The main thread's stack is 1 MiB on Windows, less than a worker's.
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(child_main)
        .ok()
        .and_then(|thread| thread.join().ok())
        .unwrap_or(EXIT_FAILED)
}

fn child_main() -> i32 {
    let (code, out) = match extract_stdin() {
        Ok(ExtractedText::Text(text)) => (0, text),
        Ok(ExtractedText::Failed(reason)) => (EXIT_FAILED, reason),
        Ok(_) => (0, String::new()),
        Err(e) => (EXIT_FAILED, format!("pdf: extractor setup: {e}")),
    };
    match std::io::stdout().write_all(out.as_bytes()) {
        Ok(()) => code,
        Err(_) => EXIT_FAILED,
    }
}

fn extract_stdin() -> std::io::Result<ExtractedText> {
    let max_text_bytes = std::env::args()
        .nth(2)
        .and_then(|arg| arg.parse().ok())
        .ok_or(std::io::ErrorKind::InvalidInput)?;
    #[cfg(target_os = "linux")]
    limit_self()?;
    let mut bytes = Vec::new();
    std::io::stdin().read_to_end(&mut bytes)?;
    Ok(text_extractor::extract(
        "document.pdf",
        "application/pdf",
        &bytes,
        max_text_bytes,
    ))
}

#[cfg(target_os = "linux")]
fn limit_self() -> std::io::Result<()> {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

    // In a container that runs out of memory, the kernel should pick this
    // process and not the server.
    let _ = std::fs::write("/proc/self/oom_score_adj", "1000");

    // The limit counts mappings, some of which the allocator already made.
    let mapped_kib: u64 = std::fs::read_to_string("/proc/self/status")?
        .lines()
        .find_map(|line| line.strip_prefix("VmSize:"))
        .and_then(|size| size.split_whitespace().next()?.parse().ok())
        .unwrap_or(0);
    for (resource, limit) in [
        (Resource::As, mapped_kib * 1024 + MAX_CHILD_BYTES),
        // Ends the child even if the server dies and cannot.
        (Resource::Cpu, TIMEOUT.as_secs()),
    ] {
        let limit = getrlimit(resource).maximum.map_or(limit, |m| m.min(limit));
        setrlimit(
            resource,
            Rlimit {
                current: Some(limit),
                maximum: Some(limit),
            },
        )?;
    }
    Ok(())
}
