//! Recorded trajectories, one JSON `Sequenced` per line, for `FakeHost` and
//! the view tests to replay. The projection tests in maki-server record them,
//! see [`RECORD`].

use std::path::{Path, PathBuf};

use crate::Sequenced;

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/testing/fixtures");
const EXTENSION: &str = "jsonl";
/// How to record the fixtures again after the projection changed.
pub const RECORD: &str = "MAKI_UPDATE_FIXTURES=1 cargo nextest run -p maki-server projection";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fixture {
    /// A prompt moves a call to the background, and its result wakes a run.
    BackgroundWake,
    /// A `task` call runs a subagent to its end.
    Subagent,
    /// The provider fails mid-answer and the retry streams it again.
    RetryMidStream,
    /// A cancel cuts the answer while it streams.
    Cancel,
}

impl Fixture {
    pub fn name(self) -> &'static str {
        match self {
            Self::BackgroundWake => "background_wake",
            Self::Subagent => "subagent",
            Self::RetryMidStream => "retry_mid_stream",
            Self::Cancel => "cancel",
        }
    }

    /// Where the recording test writes it.
    pub fn path(self) -> PathBuf {
        Path::new(DIR).join(self.name()).with_extension(EXTENSION)
    }

    fn recorded(self) -> &'static str {
        match self {
            Self::BackgroundWake => include_str!("background_wake.jsonl"),
            Self::Subagent => include_str!("subagent.jsonl"),
            Self::RetryMidStream => include_str!("retry_mid_stream.jsonl"),
            Self::Cancel => include_str!("cancel.jsonl"),
        }
    }
}

/// A broken line is a broken fixture, so it panics naming the fixture and
/// how to record it.
pub fn load(fixture: Fixture) -> Vec<Sequenced> {
    let recorded = fixture.recorded();
    assert!(
        !recorded.trim().is_empty(),
        "fixture {} was never recorded, run `{RECORD}`",
        fixture.name()
    );
    recorded
        .lines()
        .map(|line| {
            serde_json::from_str(line).unwrap_or_else(|e| {
                panic!(
                    "fixture {} has a bad line: {e}, run `{RECORD}`",
                    fixture.name()
                )
            })
        })
        .collect()
}
