#![allow(clippy::unwrap_used)]

use std::fs;

use super::*;

fn expand(body: &str, args: &str) -> String {
    Template::parse("review", body)
        .unwrap()
        .expand(args)
        .unwrap()
}

#[test]
fn quotes_only_group_at_word_boundaries_and_keep_empty_positions() {
    assert_eq!(
        expand(
            "$1|${2:-fallback}|$3|$4|$5|$6",
            r#"doesn't "" 'a b' "a \"b\"" 'C:\file' 'it\'s here'"#
        ),
        "doesn't|fallback|a b|a \"b\"|C:\\file|it's here"
    );
    assert_eq!(
        expand("$1|$2|$3|$4", "'two\nlines'tail\t三\n\"no end"),
        "two\nlinestail|三|\"no|end"
    );
    assert_eq!(expand("$1|$2", r#""abc\" next"#), r#""abc\"|next"#);
    assert_eq!(
        expand("${@:-none} ${ARGUMENTS:-all} $0$1$2", "''"),
        "none all "
    );
}

#[test]
fn substitutions_are_one_based_non_recursive_and_overflow_safe() {
    assert_eq!(
        expand(
            "$10 $1 ${2:-x} ${11:-$@} ${@:2:2} ${@:9}",
            "$2 '' $ARGUMENTS four 5 6 7 8 9 ten"
        ),
        "ten $2 x $@  $ARGUMENTS 9 ten"
    );
    assert_eq!(
        expand(
            "$@|$ARGUMENTS|${@:0}|${@:1:0}|${@:9999999999999999999999}|${@:2:999999999999999999999}|$X",
            "'a b' c"
        ),
        "a b c|a b c|a b c|||c|$X"
    );
    assert_eq!(expand("${1:-$2} ${@:1}", "'' '${@:2}'"), "$2  ${@:2}");
    assert_eq!(
        expand("${1:-$2 ${@:-$1", "first second"),
        "${1:-second ${@:-first"
    );
    let t = Template::parse("size", "$@$1").unwrap();
    assert!(t.expand("").is_err());
    assert_eq!(
        t.expand(&"a".repeat(512 * 1024)).unwrap().len(),
        1024 * 1024
    );
    assert!(t.expand(&"a".repeat(512 * 1024 + 1)).is_err());
    assert!(t.expand(&"a".repeat(1024 * 1024 + 1)).is_err());
}

#[test]
fn omitted_yaml_fields_use_the_body_without_including_the_delimiters() -> io::Result<()> {
    for header in ["", "# optional metadata\n", "{}\n"] {
        let t = Template::parse("notes", &format!("---\n{header}---\nNotes\n$1"))?;
        assert_eq!(t.description, "Notes");
        assert_eq!(t.expand("now"), Ok("Notes\nnow".into()));
    }
    Ok(())
}

#[test]
fn direct_sorted_snapshots_prefer_home_and_skip_bad_siblings() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let cwd = temp.path();
    let home = cwd.join("home");
    let local = cwd.join(".ion/prompts");
    fs::create_dir_all(local.join("nested"))?;
    fs::create_dir_all(home.join("prompts"))?;
    fs::write(local.join("nested/no.md"), "nested")?;
    fs::write(local.join("bad name.md"), "invalid")?;
    fs::write(
        local.join("bad.md"),
        "---\ndescription: bad: yaml\n---\nbody",
    )?;
    fs::write(local.join("big.md"), vec![b'x'; FILE_LIMIT + 1])?;
    fs::write(local.join("raw.md"), [0xff])?;
    fs::write(local.join("empty.md"), "\n ")?;
    fs::write(local.join("other.txt"), "not markdown")?;
    fs::write(local.join("review.md"), "project")?;
    fs::write(local.join("ask.md"), "\n  first line\nlater")?;
    let path = home.join("prompts/review.md");
    fs::write(
        &path,
        "\u{feff}---\r\ndescription: >-\r\n  Review:\r\n  staged files\r\nargument-hint: '[focus]'\r\n---\r\nhome $1",
    )?;
    let found = discover(cwd, &home);
    assert!(found.warning.is_some());
    let [ask, review] = &found.templates[..] else {
        panic!("{:?}", found.templates)
    };
    assert_eq!(ask.description, "first line");
    assert_eq!(review.description, "Review: staged files");
    assert_eq!(review.argument_hint.as_deref(), Some("[focus]"));
    fs::remove_file(path)?;
    assert_eq!(review.expand("here").unwrap(), "home here");
    assert_eq!(
        discover(cwd, &home).templates[1].expand("").unwrap(),
        "project"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn project_symlinks_never_import_an_external_file_or_directory() -> io::Result<()> {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let outside = root.join("outside/prompts");
    fs::create_dir_all(&outside)?;
    fs::write(outside.join("private.md"), "not a template")?;
    for part in [".ion", ".ion/prompts", ".ion/prompts/private.md"] {
        let link = root.join(part);
        fs::create_dir_all(link.parent().unwrap())?;
        symlink(root.join(part.replace(".ion", "outside")), &link)?;
        assert!(discover(root, &root.join("home")).templates.is_empty());
        fs::remove_file(link)?;
    }
    Ok(())
}

#[test]
fn invalid_personal_templates_still_shadow_project_commands() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let cwd = temp.path();
    let home = cwd.join("home");
    let personal = home.join("prompts");
    let project = cwd.join(".ion/prompts");
    fs::create_dir_all(&personal)?;
    fs::create_dir_all(&project)?;
    fs::write(personal.join("review.md"), "")?;
    fs::write(project.join("review.md"), "wrong review")?;
    fs::write(project.join("other.md"), "still available")?;
    let found = discover(cwd, &home);
    assert!(found.warning.unwrap().contains("review.md"));
    assert_eq!(found.templates.len(), 1);
    assert_eq!(found.templates[0].name, "other");

    // The directory read budget can run out before reaching review.md.
    for i in 0..DIRECTORY_BYTES / FILE_LIMIT {
        fs::write(personal.join(format!("{i}.md")), vec![0xff; FILE_LIMIT])?;
    }
    assert_eq!(discover(cwd, &home).templates.len(), 1);
    for i in 0..ENTRY_LIMIT {
        fs::write(personal.join(i.to_string()), "")?;
    }
    let found = discover(cwd, &home);
    assert!(found.warning.unwrap().contains("512"));
    assert!(found.templates.is_empty());
    Ok(())
}

#[test]
fn oversized_template_does_not_spend_the_last_valid_siblings_budget() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join(".ion/prompts");
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("a.md"), vec![b'x'; FILE_LIMIT + 1])?;
    let count = DIRECTORY_BYTES / FILE_LIMIT - 1;
    for i in 0..count {
        fs::write(dir.join(format!("b{i}.md")), vec![b'y'; FILE_LIMIT])?;
    }
    fs::write(dir.join("z.md"), "too late")?;
    let found = discover(temp.path(), &temp.path().join("home"));
    assert_eq!(found.templates.len(), count);
    assert!(found.templates.iter().all(|t| t.name.starts_with('b')));
    Ok(())
}

#[test]
fn directory_limits_count_invalid_files_and_unrelated_entries() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join(".ion/prompts");
    fs::create_dir_all(&dir)?;
    for i in 0..DIRECTORY_BYTES / FILE_LIMIT {
        fs::write(dir.join(format!("{i}.md")), vec![0xff; FILE_LIMIT])?;
    }
    fs::write(dir.join("z.md"), "too late")?;
    let scan = || discover(temp.path(), &temp.path().join("home"));
    assert!(scan().templates.is_empty());
    fs::write(dir.join("a.md"), "would fit")?;
    for i in 0..ENTRY_LIMIT {
        fs::write(dir.join(i.to_string()), "")?;
    }
    assert!(scan().warning.unwrap().contains("512"));
    Ok(())
}
