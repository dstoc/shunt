use std::fs;
use std::process::Command;

use shunt::{protocol::Repository, workspace::Checkout};

#[test]
fn fresh_checkout_contains_only_committed_inputs() {
    let repo = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(repo.path())
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-b", "main"]);
    fs::write(repo.path().join("fixture"), "committed").unwrap();
    git(&["add", "fixture"]);
    git(&["commit", "-m", "fixture"]);
    let head = git(&["rev-parse", "HEAD"]);
    fs::write(repo.path().join("fixture"), "uncommitted").unwrap();

    let local = |rev: &str| Repository::local(repo.path().to_owned(), rev.to_owned());
    let pinned = local("main").unwrap();
    let child = repo.path().join("child");
    fs::create_dir(&child).unwrap();
    assert!(Repository::local_context(child, "main".into()).is_err());
    assert!(Repository::local_context(repo.path().to_owned(), "0".repeat(40)).is_err());
    let scoped = Repository::local_context(repo.path().to_owned(), head.clone()).unwrap();
    let nested = Checkout::at(&scoped, Some("work/repo")).unwrap();
    assert!(nested.path().ends_with("work/repo"));
    assert_eq!(nested.revision, head);
    assert!(Checkout::at(&scoped, Some("../escape")).is_err());

    let first = Checkout::create(&pinned).unwrap();
    assert_eq!(first.revision, head);
    fs::write(first.path().join("fixture"), "left by first run").unwrap();

    assert_eq!(local("HEAD").unwrap().commit, head);
    let next = Checkout::create(&local(&head).unwrap()).unwrap();
    assert_ne!(first.path(), next.path());
    assert_eq!(
        fs::read_to_string(next.path().join("fixture")).unwrap(),
        "committed"
    );
    assert_eq!(next.revision, head);
    assert!(
        local("missing")
            .err()
            .unwrap()
            .to_string()
            .contains("missing")
    );
    // Neither the new branch tip nor the source repository's reflog is a substitute for the pin.
    git(&["checkout", "--orphan", "replacement"]);
    git(&["add", "fixture"]);
    git(&["commit", "-m", "unrelated replacement"]);
    git(&["branch", "-M", "main"]);
    let error = Checkout::create(&pinned).err().unwrap().to_string();
    assert!(error.contains(&head) && error.contains("unavailable"));
    assert_ne!(local("HEAD").unwrap().commit, head);

    let absent = Repository::local(repo.path().join("gone"), head.clone()).unwrap();
    assert!(
        Checkout::create(&absent)
            .err()
            .unwrap()
            .to_string()
            .contains("repository is unavailable")
    );
}
