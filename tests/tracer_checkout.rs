use std::fs;
use std::process::Command;

use shunt::{protocol::Repository, workspace::Workspace};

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
    let nested = Workspace::prepare(&[(&scoped, "work/repo")]).unwrap();
    assert!(nested.path().join("work/repo/.git").is_dir());
    assert!(!nested.path().join(".git").exists());
    assert_eq!(nested.checkouts[0].commit, head);
    assert!(Workspace::prepare(&[(&scoped, "../escape")]).is_err());
    assert!(Workspace::prepare(&[(&scoped, "tree"), (&scoped, "tree/nested")]).is_err());

    let first = Workspace::prepare(&[(&pinned, "repo")]).unwrap();
    assert_eq!(first.checkouts[0].commit, head);
    fs::write(first.path().join("repo/fixture"), "left by first run").unwrap();

    assert_eq!(local("HEAD").unwrap().commit, head);
    let next = Workspace::prepare(&[(&local(&head).unwrap(), "repo")]).unwrap();
    assert_ne!(first.path(), next.path());
    assert_eq!(
        fs::read_to_string(next.path().join("repo/fixture")).unwrap(),
        "committed"
    );
    assert_eq!(next.checkouts[0].commit, head);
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
    let error = Workspace::prepare(&[(&pinned, "repo")])
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains(&head) && error.contains("unavailable"));
    assert_ne!(local("HEAD").unwrap().commit, head);

    let absent = Repository::local(repo.path().join("gone"), head.clone()).unwrap();
    assert!(
        Workspace::prepare(&[(&absent, "repo")])
            .err()
            .unwrap()
            .to_string()
            .contains("repository is unavailable")
    );
}
