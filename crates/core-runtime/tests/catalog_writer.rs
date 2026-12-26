//! Exercise the same entry point as the two hosts with real child processes.
use core_app::ports::CatalogPort;
use core_runtime::catalog::{open_database, CatalogAdapter};
use std::process::{Command, Stdio};

#[test]
fn second_process_cannot_write_the_same_catalog() {
    const CHILD: &str = "DARKROOM_TEST_CATALOG_LOCK";
    if let Some(path) = std::env::var_os(CHILD) {
        let db = open_database(std::path::Path::new(&path)).unwrap();
        db.lock()
            .unwrap()
            .conn
            .execute_batch("CREATE TABLE probe(value INTEGER);")
            .unwrap();
        // Synchronize without sleeps. Parent kills us while we still own the catalog.
        println!("locked");
        let mut input = String::new();
        std::io::stdin().read_line(&mut input).unwrap();
        return;
    }
    use std::io::{BufRead, BufReader};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("catalog.db");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .env(CHILD, &path)
        .args([
            "--exact",
            "second_process_cannot_write_the_same_catalog",
            "--nocapture",
        ])
        .stdout(Stdio::piped())
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    assert!(stdout.lines().any(|line| line.unwrap().ends_with("locked")));
    let blocked = open_database(&path);
    let independent = open_database(&dir.path().join("other.db"));
    child.kill().unwrap();
    child.wait().unwrap();
    let error = blocked.err().expect("allowed a second writer");
    assert!(error.to_string().contains("in use"), "{error}");
    independent.unwrap();
    let recovered = open_database(&path).unwrap();
    recovered
        .lock()
        .unwrap()
        .conn
        .execute("INSERT INTO probe VALUES(1)", [])
        .unwrap();
    drop(recovered);
    open_database(&path).unwrap();
}

#[test]
fn worker_reference_holds_ownership_across_close_and_switch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("catalog.db");
    let catalog = CatalogAdapter::default();
    catalog.open(&path).unwrap();
    let (generation, worker) = catalog.shared().unwrap();
    catalog.close().unwrap();
    catalog.open(&dir.path().join("other.db")).unwrap();
    assert!(!catalog.is_current(generation));
    assert!(open_database(&path).is_err());
    drop(worker);
    open_database(&path).unwrap();
}

#[cfg(unix)]
#[test]
fn aliases_and_lock_failures_never_bypass_ownership() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("catalog.db");
    let lock = dir.path().join("catalog.db.writer.lock");
    std::fs::create_dir(&lock).unwrap();
    assert!(open_database(&path).is_err());
    assert!(!path.exists());
    std::fs::remove_dir(&lock).unwrap();
    let owner = open_database(&path).unwrap();
    let alias = dir.path().join("alias.db");
    symlink(&path, &alias).unwrap();
    assert!(open_database(&alias).is_err());
    let hard = dir.path().join("hard.db");
    std::fs::hard_link(&path, &hard).unwrap();
    assert!(open_database(&hard).is_err());
    std::fs::remove_file(hard).unwrap();
    drop(owner);
    open_database(&alias).unwrap();
}
