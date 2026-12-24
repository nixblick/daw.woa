//! Jede Warnung und jeder Fehler auf dem Sendeweg hat einen festen Code, der den Scrubber
//! passiert und in `docs/telemetrie.md` steht. Wer eine Warnung ohne Code einbaut, sieht es
//! hier und nicht erst, wenn sie nach einer Sendung im Log fehlt.

#![allow(clippy::unwrap_used, clippy::expect_used)] // Tests duerfen abbrechen (Regel 6 gilt fuer Produktivcode).

use std::path::{Path, PathBuf};

use woa_telemetry::scrub::{MAX_ART, is_identifier};

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            sources(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// Warnungen ohne `art = ` und die Codes der übrigen.
fn check(src: &str) -> (Vec<String>, Vec<String>) {
    let (mut unnamed, mut arts) = (Vec::new(), Vec::new());
    let calls = ["tracing::warn!(", "tracing::error!("];
    for call in calls.iter().flat_map(|c| src.split(c).skip(1)) {
        let head = call.split(';').next().unwrap();
        // Der Text der Meldung steht am Ende; der Code kommt davor.
        if !head.contains("art = ") {
            unnamed.push(head.lines().next().unwrap_or_default().to_string());
        }
        if let Some(rest) = head.split("art = \"").nth(1) {
            arts.push(rest.split('"').next().unwrap().to_string());
        }
    }
    (unnamed, arts)
}

#[test]
fn every_warning_on_the_way_to_the_stream_has_a_documented_code() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let doc = std::fs::read_to_string(root.join("docs/telemetrie.md")).unwrap();
    let mut files = Vec::new();
    for dir in [
        "crates/stream/src",
        "crates/radio/src",
        "apps/woa-streamd/src",
    ] {
        sources(&root.join(dir), &mut files);
    }
    let mut named = 0;
    for f in files {
        let (unnamed, arts) = check(&std::fs::read_to_string(&f).unwrap());
        assert!(unnamed.is_empty(), "{}: {unnamed:?}", f.display());
        for art in arts {
            named += 1;
            assert!(is_identifier(&art, MAX_ART), "{art}");
            assert!(
                !art.starts_with("radio.streamd.") || doc.contains(&format!("`{art}`")),
                "{art} fehlt in docs/telemetrie.md"
            );
        }
    }
    assert!(named > 25, "nur {named} gefunden");
}

/// Gegenprobe: Die Prüfung findet eine Warnung ohne Code.
#[test]
fn a_warning_without_a_code_is_found() {
    let (unnamed, _) = check("tracing::warn!(error = %e, \"platte weg\");");
    assert_eq!(unnamed.len(), 1);
    let (unnamed, arts) = check("tracing::warn!(art = \"radio.x\", \"platte weg\");");
    assert_eq!((unnamed.len(), arts), (0, vec!["radio.x".to_string()]));
}
