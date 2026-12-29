//! The file list of a host, asked over the wire.

use std::fs;

use maki_protocol::{FileSearch, SessionApi};
use maki_server::HostSettings;
use maki_server::testing::scripted_host;
use tempfile::TempDir;

use super::{FEED_CAPACITY, remote_host};
use crate::testing::{NO_LATENCY, Pipes};

const FILE: &str = "main.rs";

#[tokio::test]
async fn the_files_of_the_host_cross_the_wire() {
    let cwd = TempDir::new().unwrap();
    fs::write(cwd.path().join(FILE), "").unwrap();
    let (host, _state) = scripted_host(Vec::new(), HostSettings::default());
    let remote = remote_host(&Pipes::new(host, NO_LATENCY), FEED_CAPACITY).await;
    let search = FileSearch {
        cwd: cwd.path().to_path_buf(),
        query: FILE.into(),
    };
    let found = loop {
        let found = remote.files(search.clone()).await.unwrap();
        if found.complete {
            break found;
        }
    };
    assert_eq!(found.paths, [FILE]);
}
