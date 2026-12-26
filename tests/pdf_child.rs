//! The PDF extractor child, run through the real binary: only a separate
//! process can show that a document kills the extractor and not its caller.

use std::path::Path;
use std::time::{Duration, Instant};

use oxicloud::infrastructure::services::search_index::pdf_child::extract_with;
use oxicloud::infrastructure::services::search_index::text_extractor::ExtractedText;

async fn extract(pdf: &[u8], timeout: Duration) -> ExtractedText {
    let exe = Path::new(env!("CARGO_BIN_EXE_oxicloud"));
    extract_with(exe, pdf, 1024 * 1024, timeout).await
}

/// One page showing `content`, which may paint the form XObject `/F` holding
/// `form`.
fn pdf(content: &str, form: &str) -> Vec<u8> {
    let stream = |dict: &str, data: &str| {
        let len = data.len();
        format!("<< {dict} /Length {len} >>\nstream\n{data}\nendstream")
    };
    let resources = "<< /Font << /H 5 0 R >> /XObject << /F 6 0 R >> >>";
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
             /Contents 4 0 R /Resources {resources} >>"
        ),
        stream("", content),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        stream(
            &format!("/Type /XObject /Subtype /Form /Resources {resources}"),
            form,
        ),
    ];

    let mut out = "%PDF-1.4\n".to_owned();
    let mut xref = "xref\n0 7\n0000000000 65535 f \n".to_owned();
    for (i, object) in objects.iter().enumerate() {
        xref += &format!("{:010} 00000 n \n", out.len());
        out += &format!("{} 0 obj\n{object}\nendobj\n", i + 1);
    }
    let start = out.len();
    out += &format!("{xref}trailer\n<< /Size 7 /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n");
    out.into_bytes()
}

const HELLO: &str = "BT /H 12 Tf 72 700 Td (Hello bravas) Tj ET";
const MINUTE: Duration = Duration::from_secs(60);

#[tokio::test]
async fn an_ordinary_pdf_yields_its_text() {
    let out = extract(&pdf(HELLO, HELLO), MINUTE).await;
    assert!(
        matches!(&out, ExtractedText::Text(t) if t.contains("Hello bravas")),
        "{out:?}"
    );
}

#[tokio::test]
async fn a_document_that_is_no_pdf_reports_why() {
    let out = extract(b"definitely not a pdf", MINUTE).await;
    assert!(
        matches!(&out, ExtractedText::Failed(r) if r.starts_with("pdf: ")),
        "{out:?}"
    );
}

/// A form that paints itself recurses until the stack is gone. That is an
/// abort, not a panic: under 1 KiB of PDF took the whole server down.
#[tokio::test]
async fn a_pdf_that_kills_the_extractor_is_failed() {
    let out = extract(&pdf("/F Do", "/F Do"), MINUTE).await;
    assert!(
        matches!(&out, ExtractedText::Failed(r) if r.contains("died")),
        "{out:?}"
    );
}

/// Extraction had no time limit at all, and one stuck document stops the
/// single worker for everyone.
#[tokio::test]
async fn a_pdf_that_takes_too_long_is_failed() {
    let slow = pdf(&"/F Do ".repeat(200_000), &HELLO.repeat(200));
    let started = Instant::now();
    let out = extract(&slow, Duration::from_secs(1)).await;
    assert!(
        matches!(&out, ExtractedText::Failed(r) if r.contains("timed out")),
        "{out:?}"
    );
    assert!(started.elapsed() < MINUTE);
}

/// A child that never started says nothing about the document.
#[tokio::test]
async fn a_missing_executable_does_not_fail_the_document() {
    let out = extract_with(Path::new("no-such-binary"), b"", 1024, MINUTE).await;
    assert!(matches!(out, ExtractedText::Interrupted(_)), "{out:?}");
}

/// A service stop signals the child too. Taken for an answer, it cost the
/// document its place in content search.
#[cfg(unix)]
#[tokio::test]
async fn a_service_stop_is_told_apart() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("stopped");
    std::fs::write(&exe, "#!/bin/sh\nkill -TERM $$\n").unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = extract_with(&exe, b"", 1024, MINUTE).await;
    assert!(matches!(out, ExtractedText::Stopped), "{out:?}");
}
