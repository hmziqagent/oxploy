#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

use oxploy_test_support::{containers::shared_database_url, skip_without_database};
use sea_orm::{ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, Statement};

use super::*;

const KEY: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

fn put(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn read(root: &Path, path: &str) -> String {
    std::fs::read_to_string(root.join(path)).unwrap()
}

fn data_dir(root: &Path) -> PathBuf {
    let data = root.join("data");
    put(&data, "traefik/acme.json", "certificates");
    put(&data, "OXPLOY_DATA_KEY", &format!("OXPLOY_DATA_KEY='{KEY}'\n"));
    put(&data, "notes/copy-of-key", KEY);
    put(&data, "monitoring/series", "metrics");
    put(&data, "local-backups/b/app/web-server/1.dump", "older archive");
    put(&data, "local-backups/b/app/postgres/1.dump", "a dump");
    #[cfg(unix)]
    std::os::unix::fs::symlink("traefik/acme.json", data.join("link")).unwrap();
    data
}

fn options(include_data_key: bool) -> ArchiveOptions {
    ArchiveOptions {
        panel_version: "1.0.0".to_owned(),
        data_key: Some(KEY.to_owned()),
        include_data_key,
    }
}

fn archive_of(root: &Path, include_data_key: bool) -> PathBuf {
    let data = data_dir(root);
    let dump = root.join("database.dump");
    std::fs::write(&dump, "PGDMP the rows").unwrap();
    let out = root.join("archive.tar");
    write_archive(&data, &dump, &out, &options(include_data_key)).unwrap();
    out
}

fn contains(path: &Path, text: &str) -> bool {
    std::fs::read(path).unwrap().windows(text.len()).any(|window| window == text.as_bytes())
}

#[test]
fn the_archive_holds_the_dump_the_files_and_their_checksums_but_not_the_key() {
    let tmp = tempfile::tempdir().unwrap();
    let archive = archive_of(tmp.path(), false);
    assert!(!contains(&archive, KEY));

    let unpacked = unpack(&archive, &tmp.path().join("staging")).unwrap();
    let manifest = unpacked.manifest.unwrap();
    let listed: Vec<&str> = manifest.files.iter().map(|file| file.path.as_str()).collect();
    assert_eq!(listed, ["link", "local-backups/b/app/postgres/1.dump", "traefik/acme.json"]);
    assert_eq!(manifest.data_key_fingerprint, Some(key_fingerprint(KEY)));
    assert!(!manifest.includes_data_key);
    assert_eq!(unpacked.data_key, None);
    assert_eq!(read(&unpacked.files, "traefik/acme.json"), "certificates");
    assert_eq!(std::fs::read_to_string(unpacked.dump.unwrap()).unwrap(), "PGDMP the rows");
}

#[test]
fn the_key_is_in_the_archive_only_when_asked_for() {
    let tmp = tempfile::tempdir().unwrap();
    let archive = archive_of(tmp.path(), true);
    let unpacked = unpack(&archive, &tmp.path().join("staging")).unwrap();
    assert_eq!(unpacked.data_key.as_deref(), Some(KEY));
    assert!(unpacked.files.join(DATA_KEY_FILE).is_file());
}

fn refusal(archive: &Path, staging: &Path) -> String {
    unpack(archive, staging).unwrap_err().to_string()
}

#[test]
fn a_damaged_archive_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let archive = archive_of(tmp.path(), false);
    let bytes = std::fs::read(&archive).unwrap();

    let cut = tmp.path().join("cut.tar");
    std::fs::write(&cut, &bytes[..bytes.len() / 1024 * 512]).unwrap();
    assert!(refusal(&cut, &tmp.path().join("s1")).contains("cut short"));

    let changed = tmp.path().join("changed.tar");
    let mut other = bytes;
    let at = other.windows(12).position(|window| window == b"certificates").unwrap();
    other[at] = b'C';
    std::fs::write(&changed, other).unwrap();
    assert!(refusal(&changed, &tmp.path().join("s2")).contains("checksum"));
}

#[test]
fn an_entry_that_leaves_the_tree_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let archive = tmp.path().join("evil.tar");
    let mut tar = tar::Builder::new(std::fs::File::create(&archive).unwrap());
    let mut header = tar::Header::new_gnu();
    header.set_size(1);
    header.set_mode(0o644);
    header.as_old_mut().name[..7].copy_from_slice(b"../evil");
    header.set_cksum();
    tar.append(&header, &b"x"[..]).unwrap();
    tar.into_inner().unwrap();
    assert!(refusal(&archive, &tmp.path().join("staging")).contains("outside"));
    assert!(!tmp.path().join("evil").exists());
}

fn legacy_archive(root: &Path) -> PathBuf {
    let source = root.join("legacy");
    put(&source, "traefik/acme.json", "restored");
    put(&source, "oxploy.env", "DATABASE_URL=old-host\n");
    put(&source, ".setup-complete", "");
    let archive = root.join("legacy.tar");
    let mut tar = tar::Builder::new(std::fs::File::create(&archive).unwrap());
    tar.append_dir_all(".", &source).unwrap();
    tar.into_inner().unwrap();
    archive
}

#[test]
fn files_are_replaced_kept_and_can_be_put_back() {
    let tmp = tempfile::tempdir().unwrap();
    let archive = legacy_archive(tmp.path());
    let unpacked = unpack(&archive, &tmp.path().join("staging")).unwrap();
    assert!(unpacked.manifest.is_none());

    let target = tmp.path().join("target");
    put(&target, "traefik/acme.json", "current");
    put(&target, "oxploy.env", "DATABASE_URL=this-host\n");
    put(&target, "untouched", "stays");
    let kept = tmp.path().join("kept");
    let applied = apply_files(&unpacked.files, &target, &kept).unwrap();

    assert_eq!(read(&target, "traefik/acme.json"), "restored");
    assert_eq!(read(&kept, "traefik/acme.json"), "current");
    assert_eq!(read(&target, "oxploy.env"), "DATABASE_URL=this-host\n");
    assert_eq!(read(&target, "oxploy.env.from-backup"), "DATABASE_URL=old-host\n");
    assert_eq!(read(&target, "untouched"), "stays");
    assert!(!target.join(".setup-complete").exists());

    applied.undo().unwrap();
    assert_eq!(read(&target, "traefik/acme.json"), "current");
    assert!(!target.join("oxploy.env.from-backup").exists());
}

fn database_url(url: &str, name: &str) -> String {
    let at = url.rfind('/').unwrap();
    format!("{}/{name}", &url[..at])
}

async fn names_like(admin: &DatabaseConnection, name: &str) -> Vec<String> {
    admin
        .query_all(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT datname FROM pg_database WHERE datname LIKE $1 ORDER BY datname",
            [format!("{name}%").into()],
        ))
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get("", "datname").unwrap())
        .collect()
}

async fn has_marker(url: &str) -> bool {
    let db = Database::connect(url).await.unwrap();
    let found = db.execute_unprepared("SELECT 1 FROM marker").await.is_ok();
    db.close().await.unwrap();
    found
}

struct Target {
    tmp: tempfile::TempDir,
    admin: DatabaseConnection,
    name: String,
    options: RestoreOptions,
}

async fn target(pg_restore: &str) -> Target {
    let tmp = tempfile::tempdir().unwrap();
    let server = shared_database_url().await;
    let admin = Database::connect(database_url(&server, "postgres")).await.unwrap();
    let name = format!("panel_{}", ulid::Ulid::new().to_string().to_lowercase());
    admin.execute_unprepared(&format!("CREATE DATABASE {name}")).await.unwrap();
    let url = database_url(&server, &name);
    let db = Database::connect(&url).await.unwrap();
    db.execute_unprepared("CREATE TABLE marker (id int)").await.unwrap();
    db.close().await.unwrap();

    let bin = tmp.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink(pg_restore, bin.join("pg_restore")).unwrap();
    let archive = archive_of(tmp.path(), false);
    let data = tmp.path().join("new-host");
    put(&data, "traefik/acme.json", "fresh install");
    let options = RestoreOptions {
        archive,
        data_dir: data,
        database_url: url,
        data_key: Some(KEY.to_owned()),
        panel_version: "1.0.0".to_owned(),
        pg_bin_dir: Some(bin),
    };
    Target { tmp, admin, name, options }
}

async fn drop_all(target: &Target) {
    for name in names_like(&target.admin, &target.name).await {
        target
            .admin
            .execute_unprepared(&format!("DROP DATABASE {name} WITH (FORCE)"))
            .await
            .unwrap();
    }
}

fn assert_nothing_changed(target: &Target) {
    assert_eq!(read(&target.options.data_dir, "traefik/acme.json"), "fresh install");
    let entries = std::fs::read_dir(&target.options.data_dir).unwrap().count();
    assert_eq!(entries, 1, "no staging, kept or key file is left behind");
}

#[tokio::test]
async fn a_restore_swaps_the_database_and_keeps_what_it_replaced() {
    if skip_without_database().await {
        return;
    }
    let target = target("/bin/true").await;

    let report = restore_instance(&target.options).await.unwrap();

    let previous = report.previous_database.unwrap();
    assert!(report.database && report.key_written);
    assert_eq!(names_like(&target.admin, &target.name).await.len(), 2);
    let server = target.options.database_url.clone();
    assert!(has_marker(&database_url(&server, &previous)).await);
    assert!(!has_marker(&server).await);
    let data = &target.options.data_dir;
    assert_eq!(read(data, "traefik/acme.json"), "certificates");
    assert_eq!(read(&report.kept_files.unwrap(), "traefik/acme.json"), "fresh install");
    assert!(read(data, DATA_KEY_FILE).contains(KEY));
    drop_all(&target).await;
}

#[tokio::test]
async fn a_restore_is_refused_while_the_panel_is_connected() {
    if skip_without_database().await {
        return;
    }
    let target = target("/bin/true").await;
    let panel = Database::connect(&target.options.database_url).await.unwrap();

    let error = restore_instance(&target.options).await.unwrap_err().to_string();

    assert!(error.contains("stop the panel"), "{error}");
    assert_nothing_changed(&target);
    assert_eq!(names_like(&target.admin, &target.name).await, std::slice::from_ref(&target.name));
    panel.close().await.unwrap();
    drop_all(&target).await;
}

#[tokio::test]
async fn a_dump_that_cannot_be_read_back_changes_nothing() {
    if skip_without_database().await {
        return;
    }
    let target = target("/bin/false").await;

    let error = restore_instance(&target.options).await.unwrap_err().to_string();

    assert!(error.contains("pg_restore"), "{error}");
    assert_nothing_changed(&target);
    assert_eq!(names_like(&target.admin, &target.name).await, std::slice::from_ref(&target.name));
    assert!(has_marker(&target.options.database_url).await);
    drop_all(&target).await;
}

#[tokio::test]
async fn a_restore_without_the_data_key_is_refused() {
    if skip_without_database().await {
        return;
    }
    let mut target = target("/bin/true").await;
    target.options.data_key = None;

    let error = restore_instance(&target.options).await.unwrap_err().to_string();

    assert!(error.contains("OXPLOY_DATA_KEY"), "{error}");
    assert_nothing_changed(&target);
    assert!(target.tmp.path().join("archive.tar").is_file());
    drop_all(&target).await;
}

#[tokio::test]
async fn the_dump_is_what_pg_dump_writes_and_is_for_its_owner_alone() {
    use std::os::unix::fs::PermissionsExt as _;

    let tmp = tempfile::tempdir().unwrap();
    let url = "postgres://panel:secret@db.invalid:5432/oxploy";
    let out = tmp.path().join("database.dump");

    let database = PanelDatabase::detect(url, Some(PathBuf::from("/bin"))).await.unwrap();
    assert!(database.dump(&out).await.is_err(), "there is no pg_dump in /bin");

    let bin = tmp.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let pg_dump = bin.join("pg_dump");
    std::fs::write(&pg_dump, "#!/bin/sh\nprintf 'PGDMP %s %s' \"$PGUSER\" \"$PGPASSWORD\"\n")
        .unwrap();
    std::fs::set_permissions(&pg_dump, std::fs::Permissions::from_mode(0o700)).unwrap();
    let database = PanelDatabase::detect(url, Some(bin)).await.unwrap();
    database.dump(&out).await.unwrap();

    assert_eq!(std::fs::read_to_string(&out).unwrap(), "PGDMP panel secret");
    assert_eq!(std::fs::metadata(&out).unwrap().permissions().mode() & 0o777, 0o600);
}
