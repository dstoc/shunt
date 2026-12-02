use std::fs;
use std::process::Command;

use shunt::workspace::Checkout;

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

    let first = Checkout::create(repo.path(), "main").unwrap();
    assert_eq!(first.revision, head);
    fs::write(first.path().join("fixture"), "left by first run").unwrap();

    let next = Checkout::create(repo.path(), &head).unwrap();
    assert_ne!(first.path(), next.path());
    assert_eq!(
        fs::read_to_string(next.path().join("fixture")).unwrap(),
        "committed"
    );
    assert_eq!(next.revision, head);
    assert!(Checkout::create(repo.path(), "missing").is_err());
}
