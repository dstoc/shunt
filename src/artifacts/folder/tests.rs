use super::*;

fn file(path: &str, content: &[u8]) -> UploadFile {
    UploadFile {
        entry: Entry {
            path: path.into(),
            bytes: content.len(),
            sha256: hex::encode(digest(&SHA256, content)),
        },
        content_base64: STANDARD.encode(content),
    }
}

fn upload(files: Vec<UploadFile>) -> Result<CheckedFolder> {
    CheckedFolder::validate(&serde_json::to_vec(&Payload { files })?)
}

#[test]
fn manifest_and_members_are_canonical_and_opaque() -> Result<()> {
    let html = b"<html>fixture</html>\x00\xff";
    let a = upload(vec![
        file("out/page.html", html),
        file("empty", b""),
        file("copy", html),
    ])?;
    let b = upload(vec![
        file("copy", html),
        file("out/page.html", html),
        file("empty", b""),
    ])?;
    let manifest = a.manifest()?;
    assert_eq!(manifest, b.manifest()?);
    let entries: Vec<Entry> = serde_json::from_slice(&manifest)?;
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect::<Vec<_>>(),
        ["copy", "empty", "out/page.html"]
    );
    assert_eq!(entries[0].sha256, entries[2].sha256);
    assert_eq!(a.member("out/page.html"), Some(html.as_slice()));
    assert_eq!(a.member("empty"), Some(b"".as_slice()));
    assert!(a.member("out").is_none());
    assert!(a.member("Out/page.html").is_none());
    Ok(())
}

#[test]
fn invalid_paths_duplicates_and_file_directory_collisions_are_rejected() {
    for path in [
        "",
        "/absolute",
        "a//b",
        "a/./b",
        "../b",
        "a/..",
        "a/",
        "a\\b",
        "C:/file",
        "a\u{0000}b",
        "a%2fb",
    ] {
        assert!(upload(vec![file(path, b"x")]).is_err(), "{path:?}");
    }
    assert!(upload(vec![file(&"a".repeat(MAX_PATH + 1), b"x")]).is_err());
    assert!(upload(vec![file("a", b"x"), file("a", b"y")]).is_err());
    // An unrelated name can sort between the file and its descendant.
    assert!(
        upload(vec![
            file("a/z", b"x"),
            file("a-aux", b"x"),
            file("a", b"x")
        ])
        .is_err()
    );
}

#[test]
fn all_size_limits_hold_including_repeated_content() -> Result<()> {
    let full = vec![0; super::super::LIMIT];
    let files = |n: usize, content: &[u8]| {
        (0..n)
            .map(|i| file(&format!("part-{i:02}"), content))
            .collect()
    };
    assert!(upload(vec![]).is_err());
    assert!(upload(files(MAX_FILES, b""))?.member("part-15").is_some());
    assert!(upload(files(MAX_FILES + 1, b"")).is_err());
    assert!(upload(vec![file("big", &vec![0; full.len() + 1])]).is_err());
    assert!(
        upload(files(MAX_CONTENT / full.len(), &full))?
            .member("part-03")
            .is_some()
    );
    assert!(upload(files(MAX_CONTENT / full.len() + 1, &full)).is_err());
    let mut body = serde_json::to_vec(&Payload {
        files: files(1, b""),
    })?;
    body.resize(MAX_PAYLOAD, b' ');
    CheckedFolder::validate(&body)?;
    body.push(b' ');
    assert!(CheckedFolder::validate(&body).is_err());
    Ok(())
}

#[test]
fn incomplete_malformed_or_mismatched_payload_returns_no_folder() -> Result<()> {
    let mut wrong_digest = file("wrong", b"one");
    wrong_digest.entry.sha256 = file("right", b"two").entry.sha256;
    assert!(upload(vec![file("good", b"ok"), wrong_digest]).is_err());
    let mut wrong_length = file("short", b"123");
    wrong_length.entry.bytes -= 1;
    assert!(upload(vec![wrong_length]).is_err());
    let mut wrong_encoding = file("encoding", b"x");
    wrong_encoding.content_base64 = "!!!!".into();
    assert!(upload(vec![wrong_encoding]).is_err());
    let mut oversized_encoding = file("too-many-bytes", b"x");
    oversized_encoding.content_base64 = STANDARD.encode(vec![0; super::super::LIMIT]);
    assert!(upload(vec![oversized_encoding]).is_err());
    let mut body = serde_json::to_vec(&Payload {
        files: vec![file("partial", b"x")],
    })?;
    body.pop();
    assert!(CheckedFolder::validate(&body).is_err());
    Ok(())
}

#[test]
fn manifest_hash_pins_every_sorted_entry() -> Result<()> {
    let folder = upload(vec![file("a", b"early"), file("z", b"later")])?;
    let expected = folder.digest();
    let mut entries: Vec<Entry> = serde_json::from_slice(&folder.manifest()?)?;
    assert_eq!(manifest_digest(entries.iter())?, expected);
    entries.reverse();
    assert!(manifest_digest(entries.iter()).is_err());
    entries.remove(0);
    assert_ne!(manifest_digest(entries.iter())?, expected);
    Ok(())
}

#[test]
fn source_rejects_unix_socket() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let _sock = std::os::unix::net::UnixListener::bind(dir.path().join("sock"))?;
    let err = super::source::encode(dir.path()).unwrap_err();
    assert!(err.to_string().contains("regular file"), "{err}");
    Ok(())
}
