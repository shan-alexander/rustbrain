//! CLI coverage for bootstrap, doctor, note, query filters.

use assert_cmd::cargo::cargo_bin_cmd;
use predicates::prelude::*;
use std::fs;
use tempfile::tempdir;

#[test]
fn bootstrap_doctor_note_query_filters() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("README.md"),
        "# CoolCrate\n\n## Why\n\nBecause local tools.\n\n## Features\n\n- Fast\n",
    )
    .unwrap();
    fs::write(root.join(".gitignore"), "target/\n*.log\n").unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"coolcrate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), "/// hi\npub fn greet() {}\n").unwrap();

    cargo_bin_cmd!("rustbrain")
        .current_dir(root)
        .args(["bootstrap", "--yes", "--write", "."])
        .assert()
        .success()
        .stdout(predicate::str::contains("create").or(predicate::str::contains("wrote")));

    assert!(root.join(".rustbrainignore").is_file());
    assert!(root.join("docs/goals/from-readme.md").is_file());
    assert!(root.join("docs/adr/TEMPLATE.md").is_file());
    assert!(root.join("AGENTS.md").is_file());
    let agents = fs::read_to_string(root.join("AGENTS.md")).unwrap();
    assert!(agents.contains("rustbrain"));
    assert!(
        agents.contains("<!-- rustbrain-agents-md:"),
        "fresh AGENTS.md should be the thin rustbrain mandate"
    );
    assert!(
        !agents.contains("## First time"),
        "AGENTS.md must not contain the old CLI cookbook"
    );
    assert!(
        root.join("SKILL.md").is_file(),
        "no harness dir → repo-root SKILL.md"
    );

    cargo_bin_cmd!("rustbrain")
        .current_dir(root)
        .args(["sync", "."])
        .assert()
        .success()
        .stdout(predicate::str::contains("sync complete"));

    cargo_bin_cmd!("rustbrain")
        .current_dir(root)
        .args(["doctor", "."])
        .assert()
        .success()
        .stdout(predicate::str::contains("nodes="));

    cargo_bin_cmd!("rustbrain")
        .current_dir(root)
        .args([
            "note",
            "new",
            "--type",
            "concept",
            "--title",
            "Agent Note",
            "--note",
            "Body from an AI agent.",
            "--sync",
            "-w",
            ".",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("wrote"));

    cargo_bin_cmd!("rustbrain")
        .current_dir(root)
        .args(["query", "agent", "--no-symbols", "-w", "."])
        .assert()
        .success()
        .stdout(predicate::str::contains("Agent Note"));

    cargo_bin_cmd!("rustbrain")
        .current_dir(root)
        .args(["context", "why local tools", "-F", "markdown", "-w", "."])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("packed:").or(predicate::str::contains("rustbrain context")),
        );

    cargo_bin_cmd!("rustbrain")
        .current_dir(root)
        .args(["links", "-w", "."])
        .assert()
        .success();

    cargo_bin_cmd!("rustbrain")
        .current_dir(root)
        .args([
            "context",
            "-p",
            "local tools",
            "-F",
            "markdown",
            "--no-symbols",
            "-w",
            ".",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("rustbrain context"));
}

#[test]
fn note_new_keeps_its_type_when_a_tag_is_yaml_syntax() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let run = |args: &[&str]| {
        cargo_bin_cmd!("rustbrain")
            .current_dir(root)
            .args(args)
            .assert()
            .success()
    };
    run(&["init", "."]);
    run(&[
        "note",
        "new",
        "--type",
        "adr",
        "--title",
        "Senders",
        "--tags",
        "!Send,threads",
        "--aliases",
        "'static",
    ]);
    run(&["query", "Senders"]).stdout(predicate::str::contains("[adr] Senders"));
}

#[test]
fn sync_drops_deleted_notes_and_keeps_imported_ones() {
    let shared = tempdir().unwrap();
    fs::create_dir_all(shared.path().join("docs")).unwrap();
    fs::write(
        shared.path().join("docs/shared.md"),
        "# Shared Note\n\nFrom the other repo.\n",
    )
    .unwrap();
    let bundle = shared.path().join("team.brainbundle");
    let run = |dir: &std::path::Path, args: &[&str]| {
        cargo_bin_cmd!("rustbrain")
            .current_dir(dir)
            .args(args)
            .assert()
            .success()
    };
    run(shared.path(), &["init", "."]);
    run(shared.path(), &["sync"]);
    run(
        shared.path(),
        &["export", "--out", bundle.to_str().unwrap()],
    );

    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("docs")).unwrap();
    fs::write(root.join("docs/raft.md"), "# Raft\n\nLeader election.\n").unwrap();
    fs::write(root.join("docs/a.md"), "# A\n\nSee [[raft]].\n").unwrap();
    run(root, &["init", "."]);
    run(root, &["sync"]);
    run(root, &["import", "--input", bundle.to_str().unwrap()]);
    run(root, &["query", "election"]).stdout(predicate::str::contains("docs/raft"));

    fs::remove_file(root.join("docs/raft.md")).unwrap();
    run(root, &["sync"]).stderr(predicate::str::contains("removed 1 node(s)"));
    run(root, &["query", "election"]).stdout(predicate::str::contains("docs/raft").not());
    run(root, &["graph", "docs/shared"]).stdout(predicate::str::contains("Shared Note"));

    run(root, &["sync"]).stderr(predicate::str::contains("removed").not());
}
