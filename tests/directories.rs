use exhume_grep::*;
use exhume_indexer::{
    PartitionKind, ensure_evidence_row, ensure_tables, index_folder, insert_partition,
};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::{
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
};
use tokio::sync::mpsc;

struct Fixture {
    _temp: tempfile::TempDir,
    source: PathBuf,
    database: PathBuf,
    partition: i64,
}
impl Fixture {
    async fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("evidence");
        for directory in [
            "keep/deep",
            "second",
            "keep-more",
            "100%_done",
            "100xxdone",
            "é",
        ] {
            std::fs::create_dir_all(source.join(directory)).unwrap();
            std::fs::write(source.join(directory).join("file.txt"), b"needle").unwrap();
        }
        std::fs::write(source.join("keep/one.txt"), b"needle").unwrap();
        std::fs::write(source.join("outside.txt"), b"needle").unwrap();
        std::fs::hard_link(source.join("keep/one.txt"), source.join("alias.txt")).unwrap();
        let database = temp.path().join("index.db");
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&database)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        ensure_tables(&pool).await.unwrap();
        ensure_evidence_row(&pool, 1, source.to_str().unwrap(), true)
            .await
            .unwrap();
        let partition = insert_partition(&pool, 1, PartitionKind::Folder, 0, 0, 512, 0, None)
            .await
            .unwrap();
        index_folder(
            1,
            partition,
            source.to_string_lossy().into_owned(),
            &pool,
            None,
            None,
        )
        .await
        .unwrap();
        pool.close().await;
        Self {
            _temp: temp,
            source,
            database,
            partition,
        }
    }
    fn request(&self, paths: &[&str]) -> SearchRequest {
        let mut request = SearchRequest::new(
            &self.database,
            1,
            MatcherOptions {
                patterns: vec![Pattern {
                    id: "indicator".into(),
                    expression: "needle".into(),
                }],
                ..Default::default()
            },
        );
        request.directories = paths
            .iter()
            .map(|path| DirectoryScope {
                path: (*path).into(),
                partition_id: Some(self.partition),
            })
            .collect();
        request
    }
}

async fn collect(request: SearchRequest) -> (SearchSummary, Vec<(i64, String)>) {
    let (tx, mut rx) = mpsc::channel(2);
    let task = tokio::spawn(search(request, tx, Arc::new(AtomicBool::new(false))));
    let mut paths = Vec::new();
    while let Some(event) = rx.recv().await {
        if let SearchEvent::Match { files, .. } = event {
            for file in std::iter::once(&files.file).chain(&files.aliases) {
                paths.push((file.partition_id, file.path.clone()));
            }
        }
    }
    (task.await.unwrap().unwrap(), paths)
}

#[tokio::test]
async fn recursive_union_has_exact_boundaries_and_no_duplicate_scans() {
    let fixture = Fixture::new().await;
    // An unreadable file outside the selected roots must never be opened.
    std::fs::remove_file(fixture.source.join("outside.txt")).unwrap();
    let (summary, paths) =
        collect(fixture.request(&["/keep", "/second", "/keep/deep", "/keep/"])).await;
    assert_eq!(summary.status, Status::Complete);
    assert_eq!(
        (summary.selected_paths, summary.scanned_files, summary.hits),
        (3, 3, 3)
    );
    assert!(
        paths
            .iter()
            .all(|(_, path)| path.starts_with("/keep/") || path.starts_with("/second/"))
    );
    let (summary, _) = collect(fixture.request(&["/100%_done", "\\é\\"])).await;
    assert_eq!(summary.status, Status::Complete);
    assert_eq!(
        summary.hits, 2,
        "SQL wildcard characters and Unicode must match literally"
    );
    let (summary, _) = collect(fixture.request(&["/KEEP"])).await;
    assert_eq!(
        summary.hits, 0,
        "indexed scope matching remains case-sensitive"
    );
}

#[tokio::test]
async fn each_directory_stays_bound_to_its_own_partition() {
    let fixture = Fixture::new().await;
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(SqliteConnectOptions::new().filename(&fixture.database))
        .await
        .unwrap();
    let other = insert_partition(&pool, 1, PartitionKind::Folder, 0, 0, 512, 0, None)
        .await
        .unwrap();
    index_folder(
        1,
        other,
        fixture.source.to_string_lossy().into_owned(),
        &pool,
        None,
        None,
    )
    .await
    .unwrap();
    pool.close().await;
    let mut request = fixture.request(&["/keep"]);
    request.directories.push(DirectoryScope {
        path: "/second".into(),
        partition_id: Some(other),
    });
    let (summary, paths) = collect(request).await;
    assert_eq!(summary.hits, 3);
    assert!(
        paths
            .iter()
            .all(|(partition, path)| if *partition == other {
                path.starts_with("/second/")
            } else {
                path.starts_with("/keep/")
            })
    );
    let (summary, paths) = collect(fixture.request(&["/"])).await;
    assert_eq!(summary.status, Status::Complete);
    assert!(
        paths
            .iter()
            .all(|(partition, _)| *partition == fixture.partition)
    );
}

#[tokio::test]
async fn legacy_filter_intersects_union_and_old_json_requests_still_work() {
    let fixture = Fixture::new().await;
    let mut request = fixture.request(&["/keep/deep", "/second"]);
    request.directory = Some("/keep".into());
    let (summary, _) = collect(request).await;
    assert_eq!(summary.hits, 1);
    let mut old_json = serde_json::to_value(fixture.request(&[])).unwrap();
    old_json.as_object_mut().unwrap().remove("directories");
    assert!(
        serde_json::from_value::<SearchRequest>(old_json)
            .unwrap()
            .directories
            .is_empty()
    );
}

#[tokio::test]
async fn invalid_scopes_never_fall_back_to_searching_everything() {
    let fixture = Fixture::new().await;
    let mut invalid: Vec<_> = ["", "/keep/../second", "/./keep", "/bad\0path"]
        .iter()
        .map(|path| fixture.request(&[path]))
        .collect();
    let mut wrong_partition = fixture.request(&["/keep"]);
    wrong_partition.directories[0].partition_id = Some(fixture.partition + 999);
    invalid.push(wrong_partition);
    invalid.push(fixture.request(&vec!["/keep"; 129]));
    for request in invalid {
        let (tx, _rx) = mpsc::channel(2);
        assert!(
            search(request, tx, Arc::new(AtomicBool::new(false)))
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn cli_accepts_repeated_directories_as_a_recursive_union() {
    let fixture = Fixture::new().await;
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_exhume_grep"))
        .arg("--database")
        .arg(&fixture.database)
        .args([
            "--evidence-id",
            "1",
            "-e",
            "needle",
            "--directory",
            "/keep",
            "--directory",
            "/second",
            "--output",
            "ndjson",
        ])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let events: Vec<serde_json::Value> = String::from_utf8(result.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let summary = &events
        .iter()
        .find(|event| event["event"] == "finished")
        .unwrap()["summary"];
    assert_eq!(summary["hits"], 3);
    assert_eq!(summary["scanned_files"], 3);
}
