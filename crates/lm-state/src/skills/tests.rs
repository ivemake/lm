use super::*;
use std::os::unix::fs::symlink;

fn snapshot(paths: &ConfigPaths, workspace: &Path) -> Result<Option<PreparedSkills>> {
    prepare_in(
        paths,
        workspace,
        &std::env::temp_dir(),
        &BindMounts::default(),
        &Cancellation::new(),
    )
}

fn write_skill(root: &Path, name: &str, description: &str) -> PathBuf {
    let path = root.join(name);
    fs::create_dir_all(&path).unwrap();
    fs::write(
        path.join(MANIFEST),
        format!("---\r\nname: {name}\r\ndescription: {description}\r\n---\r\n\r\nInstructions\r\n"),
    )
    .unwrap();
    path
}

#[test]
fn snapshot_uses_only_winning_bundles_and_is_stable_until_drop() {
    let temp = tempfile::tempdir().unwrap();
    let paths = ConfigPaths {
        global: temp.path().join("lm/config.toml"),
    };
    let global = temp.path().join("lm/skills");
    let project = temp.path().join(".agents/skills");
    assert!(snapshot(&paths, temp.path()).unwrap().is_none());
    fs::create_dir_all(project.join("unrelated")).unwrap();
    write_skill(&global, "z", "Global only");
    let old = write_skill(&global, "alpha", "Shadowed");
    fs::write(old.join(MANIFEST), [0xff]).unwrap();
    fs::write(old.join("global-only"), "shadowed").unwrap();
    let winner = write_skill(&project, "alpha", ">-\n  Project\n  winner");
    let script = winner.join("scripts/test");
    fs::create_dir(script.parent().unwrap()).unwrap();
    fs::write(&script, b"#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&script, Permissions::from_mode(0o700)).unwrap();
    let snapshot = snapshot(&paths, temp.path()).unwrap().unwrap();
    let entries = snapshot.catalog();
    assert_eq!(
        entries.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        ["alpha", "z"]
    );
    assert_eq!(entries[0].description, "Project winner");
    assert_eq!(entries[0].path, "/skills/alpha/SKILL.md");
    let root = snapshot.directory().to_owned();
    assert!(!root.join("alpha/global-only").exists());
    assert!(root.join("z/SKILL.md").is_file());
    assert_eq!(
        fs::read(root.join("alpha/SKILL.md")).unwrap(),
        fs::read(winner.join(MANIFEST)).unwrap()
    );
    let mode = |relative| {
        fs::metadata(root.join(relative))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777
    };
    assert_eq!(mode("alpha/scripts/test"), 0o755);
    assert_eq!(mode("alpha/SKILL.md"), 0o644);
    fs::write(&script, "changed").unwrap();
    assert_ne!(
        fs::read(root.join("alpha/scripts/test")).unwrap(),
        fs::read(script).unwrap()
    );
    drop(snapshot);
    assert!(!root.exists());
}

#[test]
fn only_exact_manifest_names_can_shadow_global_skills() {
    let temp = tempfile::tempdir().unwrap();
    let paths = ConfigPaths {
        global: temp.path().join("lm/config.toml"),
    };
    write_skill(&temp.path().join("lm/skills"), "demo", "Global");
    let local = temp.path().join(".agents/skills/demo");
    fs::create_dir_all(&local).unwrap();
    let lowercase = local.join("skill.md");
    let mut body = String::from("---\nname: demo\ndescription: Local\n---\n");
    body.push_str(&"x".repeat(MAX_MANIFEST as usize));
    fs::write(&lowercase, &body).unwrap();

    // On a case-insensitive volume, lookup of SKILL.md also finds skill.md.
    let prepared = snapshot(&paths, temp.path()).unwrap().unwrap();
    assert_eq!(prepared.catalog()[0].description, "Global");

    fs::remove_file(lowercase).unwrap();
    fs::write(local.join(MANIFEST), body).unwrap();
    let error = snapshot(&paths, temp.path()).unwrap_err().to_string();
    assert!(error.contains("skill size limit exceeded"), "{error}");
}

#[test]
fn manifest_discovery_counts_non_dot_entries_including_the_manifest() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join(MANIFEST), "").unwrap();
    let bundle = File::open(temp.path()).unwrap();
    let token = Cancellation::new();
    assert!(has_manifest(&bundle, temp.path(), 1, &token).unwrap());
    let err = has_manifest(&bundle, temp.path(), 0, &token).unwrap_err();
    assert!(
        err.to_string()
            .contains("skill snapshot entry limit exceeded")
    );
}

#[test]
fn explicit_string_tag_preserves_numeric_skill_description() {
    let manifest = "---\nname: demo\ndescription: !!str 123\n---\nInstructions\n";
    assert_eq!(parse(manifest, "demo").unwrap(), "123");
}

#[test]
fn malformed_metadata_is_an_error() {
    for name in ["", "-x", "x-", "x--x", "A", "a/b", &"z".repeat(65)] {
        assert!(!valid_name(name));
    }
    for text in [
        "",
        "---\nname: ok",
        "---\nname: ok\n---\n",
        "---\nname: ok\ndescription: [\n---\n",
        "---\nname: ok\ndescription: 123\n---\n",
        "---\nname: ok\ndescription: false\n---\n",
        "---\nname: ok\ndescription: '  '\n---\n",
        "---\nname: other\ndescription: hey\n---\n",
        &format!("---\nname: ok\ndescription: {}\n---\n", "x".repeat(1025)),
    ] {
        assert!(parse(text, "ok").is_err(), "accepted {text:?}");
    }
}

#[test]
fn refuses_links_in_discovery_manifest_and_resources() {
    for relative in [
        ".agents",
        ".agents/skills",
        ".agents/skills/demo",
        ".agents/skills/demo/SKILL.md",
        ".agents/skills/demo/link",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        if relative.ends_with("/link") {
            write_skill(&temp.path().join(".agents/skills"), "demo", "Demo");
        }
        symlink(temp.path().join("missing"), &path).unwrap();
        let paths = ConfigPaths {
            global: temp.path().join("global/config.toml"),
        };
        let error = snapshot(&paths, temp.path()).unwrap_err().to_string();
        assert!(error.contains(path.to_str().unwrap()), "{error}");
    }
}

#[test]
fn oversized_files_invalid_utf8_and_special_files_fail_with_source_path() {
    let temp = tempfile::tempdir().unwrap();
    let paths = ConfigPaths {
        global: temp.path().join("global/config.toml"),
    };
    let demo = write_skill(&temp.path().join(".agents/skills"), "demo", "Example");
    let file = demo.join("resource");
    File::create(&file).unwrap().set_len(MAX_BYTES + 1).unwrap();
    let error = || snapshot(&paths, temp.path()).unwrap_err().to_string();
    assert!(error().contains(file.to_str().unwrap()));
    fs::remove_file(&file).unwrap();
    let _socket = std::os::unix::net::UnixListener::bind(&file).unwrap();
    assert!(error().contains(file.to_str().unwrap()));
    fs::remove_file(file).unwrap();
    fs::write(demo.join(MANIFEST), [0xff]).unwrap();
    assert!(error().contains(demo.join(MANIFEST).to_str().unwrap()));
}

#[test]
fn malformed_project_winner_never_falls_back_to_global() {
    let temp = tempfile::tempdir().unwrap();
    let paths = ConfigPaths {
        global: temp.path().join("lm/config.toml"),
    };
    write_skill(&temp.path().join("lm/skills"), "demo", "Global fallback");
    let local = write_skill(&temp.path().join(".agents/skills"), "demo", "[]");
    let error = snapshot(&paths, temp.path()).unwrap_err().to_string();
    assert!(
        error.contains(local.join(MANIFEST).to_str().unwrap()),
        "{error}"
    );
}

#[tokio::test]
async fn follows_global_config_link_but_not_its_skills_link() {
    let temp = tempfile::tempdir().unwrap();
    let actual = temp.path().join("dotfiles");
    let linked = temp.path().join("lm");
    fs::create_dir(&actual).unwrap();
    symlink(&actual, &linked).unwrap();
    let paths = ConfigPaths {
        global: linked.join("config.toml"),
    };
    let token = Cancellation::new();
    assert!(
        prepare(&paths, temp.path(), &token)
            .await
            .unwrap()
            .is_none()
    );
    write_skill(&actual.join("skills"), "demo", "Global");
    let snapshot = prepare(&paths, temp.path(), &token).await.unwrap().unwrap();
    assert_eq!(snapshot.catalog()[0].name, "demo");
    fs::rename(actual.join("skills"), actual.join("elsewhere")).unwrap();
    symlink(actual.join("elsewhere"), actual.join("skills")).unwrap();
    let err = prepare(&paths, temp.path(), &token).await.unwrap_err();
    assert!(
        err.to_string()
            .contains(linked.join("skills").to_str().unwrap())
    );
}

#[test]
fn resolves_temp_path_and_only_exposes_traversable_child() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let skill = write_skill(&workspace.join(".agents/skills"), "demo", "Demo");
    fs::create_dir(skill.join("resources")).unwrap();
    let paths = ConfigPaths {
        global: temp.path().join("lm/config.toml"),
    };
    let linked = temp.path().join("linked-tmp");
    symlink(temp.path(), &linked).unwrap();
    let token = Cancellation::new();
    let snapshot = prepare_in(&paths, &workspace, &linked, &BindMounts::default(), &token)
        .unwrap()
        .unwrap();
    let mount = snapshot.directory();
    assert_eq!(mount, mount.canonicalize().unwrap());
    let parent = mount.parent().unwrap().to_owned();
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&parent), 0o700);
    for dir in [
        mount.to_owned(),
        mount.join("demo"),
        mount.join("demo/resources"),
    ] {
        assert_eq!(mode(&dir), 0o755);
    }
    drop(snapshot);
    assert!(!parent.exists());
    let mount = format!("{}:/other", temp.path().display()).parse().unwrap();
    let mounts = BindMounts::prepare(&[mount], &workspace, &workspace, false).unwrap();
    assert!(
        prepare_in(&paths, &workspace, &linked, &mounts, &token)
            .unwrap_err()
            .to_string()
            .contains("outside bind mount source")
    );
    fs::remove_file(&linked).unwrap();
    symlink(&workspace, &linked).unwrap();
    assert!(
        prepare_in(&paths, &workspace, &linked, &BindMounts::default(), &token)
            .unwrap_err()
            .to_string()
            .contains("outside the workspace")
    );
}

#[test]
fn directory_walk_stops_between_entries_on_cancellation() {
    let temp = tempfile::tempdir().unwrap();
    File::create(temp.path().join("a")).unwrap();
    File::create(temp.path().join("b")).unwrap();
    let token = Cancellation::new();
    let mut seen = 0;
    let result = visit(
        &File::open(temp.path()).unwrap(),
        temp.path(),
        &token,
        |_, _, _| {
            seen += 1;
            token.cancel();
            Ok(())
        },
    );
    assert!(matches!(result, Err(Error::Interrupted)));
    assert_eq!(seen, 1);
}
