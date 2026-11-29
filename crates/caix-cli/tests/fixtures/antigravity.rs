use caix_core::{journal, contracts::{Provider, ReadingJournalRecord, ReadingSource, WindowKind}};
use std::fs;
use std::path::{Path, PathBuf};

pub fn write_fixture(home: &Path, journal: &Path) -> PathBuf {
    let root = home.join("private-antigravity-root");
    let logs = root.join("brain/private-antigravity-session/.system_generated/logs");
    fs::create_dir_all(&logs).unwrap();
    let mut transcript = String::new();
    let mut records = Vec::new();
    for day in 24..=26 {
        transcript.push_str(&format!(concat!(
            r#"{{"step_index":{day},"created_at":"2026-11-{day}T10:10:00Z","model":"gemini-4-carbon-high","#,
            r#""input_tokens":1000000,"output_tokens":1000000,"cache_read_tokens":2000000,"#,
            r#""content":"private Antigravity transcript","thinking":"private Antigravity thought","#,
            r#""tool_calls":[{{"text":"private Antigravity tool"}}]}}"#, "\n"
        ), day = day));
        let reset = caix_core::time::parse_iso(format!("2026-11-{day}T14:00:00Z").as_bytes()).unwrap();
        for (minute, pct) in [(0, 5.0), (30, 25.0)] {
            let at = caix_core::time::parse_iso(format!("2026-11-{day}T10:{minute:02}:00Z").as_bytes()).unwrap();
            records.push(ReadingJournalRecord::new(Provider::Antigravity, WindowKind::GeminiFiveHour, at, pct,
                Some(reset), ReadingSource::StatusLine).unwrap());
        }
    }
    fs::write(logs.join("transcript_full.jsonl"), transcript).unwrap();
    journal::append(journal, &records).unwrap();
    root
}
