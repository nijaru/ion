use super::*;
use crate::{ResourceSelection, Resources};

struct Work(PathBuf);

impl Work {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("ion-packages-{}", Uuid::now_v7())))
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn selection_is_atomic_and_old_bindings_pin_their_skill_paths() -> Result<()> {
    let work = Work::new();
    let work = &work.0;
    let source = work.join("bundle");
    let name = "package-custody-test";
    let command = format!("/skill:{name}");
    let skill = source.join("skills").join(name).join("SKILL.md");
    fs::create_dir_all(skill.parent().unwrap())?;
    let write = |body| {
        fs::write(
            &skill,
            format!("---\nname: {name}\ndescription: Review\n---\n{body}\n"),
        )
    };
    write("INITIAL")?;
    let config = work.join("ion");
    let packages = ResourcePackages::new(&config);
    let stop = CancellationToken::new();
    let first = packages.install(work, "bundle", stop.clone()).await?;
    let load = || Resources::load_with_settings(work, &config, &ResourceSelection::default());
    let old = load()?;
    let path = old
        .skills()
        .find(|skill| skill.name == name)
        .context("no active skill")?
        .path
        .clone();
    assert!(
        old.expand_command(&command, 4096)
            .unwrap()?
            .contains("INITIAL")
    );

    fs::write(&skill, "missing skill frontmatter")?;
    assert!(packages.update(work, "bundle", stop.clone()).await.is_err());
    assert_eq!(packages.list()?[0].digest(), first.digest());
    write("UPDATED")?;
    let second = packages.update(work, "bundle", stop.clone()).await?;
    assert_ne!(first.digest(), second.digest());
    let new = load()?;
    assert!(
        new.expand_command(&command, 4096)
            .unwrap()?
            .contains("UPDATED")
    );
    assert!(
        old.expand_command(&command, 4096)
            .unwrap()?
            .contains("INITIAL")
    );
    let (origin, files) = acquire_directory(source.canonicalize()?)?;
    assert!(
        packages
            .select(origin, files, Some(first.snapshot), &stop)
            .unwrap_err()
            .to_string()
            .contains("selection changed")
    );
    fs::remove_dir_all(&source)?;
    packages.remove(work, "bundle")?;
    assert!(packages.list()?.is_empty());
    assert!(load()?.skills().all(|skill| skill.name != name));
    assert!(path.is_file());
    drop(old);
    let _guard = packages.lock()?;
    packages.reap(&packages.read_index()?);
    assert!(!path.exists());
    assert!(
        new.expand_command(&command, 4096)
            .unwrap()?
            .contains("UPDATED")
    );
    Ok(())
}

#[tokio::test]
async fn listed_sources_take_precedence_over_aliases_and_disabled_bundles_are_not_pinned()
-> Result<()> {
    let work = Work::new();
    let a = work.0.join("a");
    let b = work.0.join("b");
    for (root, name) in [(&a, "alpha"), (&b, "beta")] {
        fs::create_dir_all(root.join("prompts"))?;
        fs::write(root.join(format!("prompts/{name}.md")), name)?;
    }
    let packages = ResourcePackages::new(&work.0.join("ion"));
    let stop = CancellationToken::new();
    let alpha = packages.install(&work.0, "a", stop.clone()).await?;
    let beta = packages.install(&work.0, "b", stop.clone()).await?;
    fs::remove_dir_all(&b)?;
    std::os::unix::fs::symlink(&a, &b)?;
    assert_eq!(
        packages.remove(&work.0, &beta.source())?.snapshot,
        beta.snapshot
    );
    assert_eq!(packages.list()?[0].snapshot, alpha.snapshot);

    let selected_prompt = packages
        .snapshots()
        .join(alpha.snapshot.to_string())
        .join("prompts/alpha.md");
    fs::write(&selected_prompt, "tampered")?;
    assert!(packages.installed(true, false)?.leases.is_empty());
    assert!(packages.installed(true, true).is_err());
    let repaired = packages.update(&work.0, "a", stop).await?;
    assert_ne!(alpha.snapshot, repaired.snapshot);
    assert_eq!(packages.installed(true, true)?.prompts.len(), 1);
    Ok(())
}
