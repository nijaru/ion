use super::*;
use std::{os::unix::fs::symlink, process};

struct Repository {
    scratch: Scratch,
    path: PathBuf,
}

impl Repository {
    fn new() -> Self {
        let scratch = Scratch::new().unwrap();
        let path = scratch.path().join("source %' with spaces");
        fs::create_dir(&path).unwrap();
        let repo = Self { scratch, path };
        repo.git(&[
            "init",
            "--quiet",
            "--template=",
            "--initial-branch=release/stable",
        ]);
        repo
    }

    fn git(&self, args: &[&str]) -> String {
        let output = process::Command::new("git")
            .current_dir(&self.path)
            .env_clear()
            .env("PATH", env::var_os("PATH").unwrap())
            .env("HOME", self.scratch.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@invalid",
                "-c",
                "commit.gpgSign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn write(&self, path: &str, bytes: &[u8]) {
        let path = self.path.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn commit(&self) -> String {
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "-m", "fixture"]);
        self.git(&["rev-parse", "HEAD"])
    }

    async fn acquire(&self, branch: Option<&str>) -> Result<Acquired> {
        acquire(
            self.path.to_str().unwrap(),
            branch,
            CancellationToken::new(),
        )
        .await
    }
}

#[test]
fn source_validation_does_not_probe_transports() {
    for invalid in [
        "relative/repo",
        "./repo",
        "host:/repo",
        "git@host:repo",
        "file:///repo",
        "https::repo",
        "ext::any-command",
        "http://example.invalid/repo",
        "ssh://example.invalid/repo",
        "https://name:secret@example.invalid/repo",
        "https://name@example.invalid/repo",
        "https://@example.invalid/repo",
        "https:///example.invalid/repo",
        "https://example.invalid/repo?arg=secret",
        "https://example.invalid/repo#branch",
        "https://example.invalid\\@elsewhere.invalid/repo",
        "https://example.invalid/repo\n",
        "/repo?query",
        "/repo#fragment",
        "/repo\0",
    ] {
        assert!(Source::parse(invalid).is_err(), "accepted {invalid:?}");
    }
    assert_eq!(
        Source::parse("https://example.invalid/owner/repo.git")
            .unwrap()
            .protocol,
        "https"
    );
    assert_eq!(Source::parse("/absolute/repo").unwrap().protocol, "file");
    for invalid in [
        "", "-opt", "nested/", "a//b", ".hidden", "foo.lock", "x*y", "x:y", "a..b", "x@{1}",
    ] {
        assert!(!valid_branch(invalid), "accepted {invalid:?}");
    }
    assert!(valid_branch("release/stable"));
}

#[tokio::test]
async fn acquires_committed_resources_and_updates_only_the_original_branch() {
    let repo = Repository::new();
    repo.write("prompts/ask.md", b"first\n");
    repo.write("prompts/ignored.txt", b"not a prompt");
    repo.write("skills/named/SKILL.md", b"nested skill");
    repo.write("skills/named/helper.md", b"not a resource");
    repo.write("skills/flat.md", b"flat skill");
    repo.write("package.json", b"not interpreted");
    repo.write(".gitattributes", b"*.md filter=fixture\n");
    symlink("nowhere", repo.path.join("unrelated.md")).unwrap();
    let first_commit = repo.commit();
    repo.write("prompts/ask.md", b"not committed");
    let first = repo.acquire(None).await.unwrap();
    assert_eq!(first.branch, "release/stable");
    assert_eq!(first.commit, first_commit);
    assert_eq!(
        first.files,
        BTreeMap::from([
            ("prompts/ask.md".into(), b"first\n".to_vec()),
            ("skills/named/SKILL.md".into(), b"nested skill".to_vec()),
            ("skills/flat.md".into(), b"flat skill".to_vec()),
        ])
    );

    repo.write("prompts/ask.md", b"updated\n");
    let updated_commit = repo.commit();
    repo.git(&["switch", "--quiet", "-c", "replacement"]);
    repo.write("prompts/ask.md", b"wrong branch\n");
    let replacement_commit = repo.commit();
    assert_eq!(repo.acquire(None).await.unwrap().commit, replacement_commit);
    let update = repo.acquire(Some(&first.branch)).await.unwrap();
    assert_eq!(update.branch, first.branch);
    assert_eq!(update.commit, updated_commit);
    assert_eq!(update.files[Path::new("prompts/ask.md")], b"updated\n");

    repo.git(&["branch", "-D", &first.branch]);
    // A fully qualified branch can otherwise DWIM into this tag in git fetch.
    repo.git(&["tag", "refs/heads/release/stable", &replacement_commit]);
    assert!(repo.acquire(Some(&first.branch)).await.is_err());
    repo.git(&["switch", "--quiet", "--detach"]);
    assert!(repo.acquire(None).await.is_err());
    fs::rename(&repo.path, repo.path.with_extension("git")).unwrap();
    assert!(repo.acquire(Some("replacement")).await.is_err());
}

#[tokio::test]
async fn local_upload_pack_does_not_execute_source_configuration() {
    let repo = Repository::new();
    repo.write("prompts/ask.md", b"committed Markdown\n");
    repo.write(".gitattributes", b"*.md filter=fixture\n");
    let commit = repo.commit();
    for key in [
        "uploadpack.packObjectsHook",
        "core.alternateRefsCommand",
        "filter.fixture.smudge",
    ] {
        repo.git(&["config", key, "touch ran-source-command; exit 1"]);
    }
    let result = repo.acquire(None).await.unwrap();
    assert_eq!(result.commit, commit);
    assert_eq!(
        result.files[Path::new("prompts/ask.md")],
        b"committed Markdown\n"
    );
    assert!(!repo.path.join("ran-source-command").exists());
    assert!(!repo.path.join(".git/ran-source-command").exists());
}

#[tokio::test]
async fn fetch_failure_after_advertisement_is_not_retried() {
    let repo = Repository::new();
    repo.write("prompts/ask.md", b"prompt");
    repo.commit();
    let blob = repo.git(&["rev-parse", "HEAD:prompts/ask.md"]);
    let object = repo
        .path
        .join(".git/objects")
        .join(&blob[..2])
        .join(&blob[2..]);
    fs::remove_file(object).unwrap();
    let error = repo.acquire(None).await.unwrap_err();
    assert!(
        error.to_string().contains("fetch package commit"),
        "{error:#}"
    );
}

#[tokio::test]
async fn refuses_symlinks_and_gitlinks_in_resource_positions() {
    for target in [
        "prompts",
        "prompts/link.md",
        "skills/link",
        "skills/named/SKILL.md",
    ] {
        let repo = Repository::new();
        let path = repo.path.join(target);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        symlink("/not-an-ion-resource", path).unwrap();
        repo.commit();
        let error = repo.acquire(None).await.unwrap_err();
        assert!(error.to_string().contains("not a"), "{error:#}");
    }
    let repo = Repository::new();
    repo.write("prompts/ask.md", b"valid prompt");
    let commit = repo.commit();
    repo.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("160000,{commit},skills/nested"),
    ]);
    repo.git(&["commit", "--quiet", "-m", "gitlink"]);
    let error = repo.acquire(None).await.unwrap_err();
    assert!(error.to_string().contains("not a tree"), "{error:#}");
}

#[tokio::test]
async fn acquisition_bounds_file_bytes_total_bytes_and_count() {
    let repo = Repository::new();
    repo.write("prompts/large.md", &vec![b'a'; MAX_RESOURCE_BYTES + 1]);
    repo.commit();
    let error = repo.acquire(None).await.unwrap_err();
    assert!(error.to_string().contains("byte limit"), "{error:#}");

    fs::remove_file(repo.path.join("prompts/large.md")).unwrap();
    for i in 0..=MAX_PACKAGE_BYTES / MAX_RESOURCE_BYTES {
        repo.write(
            &format!("prompts/bulk-{i}.md"),
            &vec![b'a'; MAX_RESOURCE_BYTES],
        );
    }
    repo.commit();
    let error = repo.acquire(None).await.unwrap_err();
    assert!(error.to_string().contains("byte limit"), "{error:#}");

    fs::remove_dir_all(repo.path.join("prompts")).unwrap();
    for i in 0..=MAX_PACKAGE_FILES {
        repo.write(&format!("prompts/item-{i}.md"), b"prompt");
    }
    repo.commit();
    let error = repo.acquire(None).await.unwrap_err();
    assert!(error.to_string().contains("too many entries"), "{error:#}");
}

#[tokio::test]
async fn incoming_pack_is_subject_to_an_os_file_size_limit() {
    let repo = Repository::new();
    let mut incompressible = vec![0; 96 * 1024];
    getrandom::fill(&mut incompressible).unwrap();
    repo.write("not-a-resource", &incompressible);
    repo.write("prompts/ask.md", b"prompt");
    repo.commit();

    let source = Source::parse(repo.path.to_str().unwrap()).unwrap();
    let scratch = Scratch::new().unwrap();
    let stop = CancellationToken::new();
    let mut git = Git::new(scratch.path(), &source, &stop, Instant::now() + DEADLINE).unwrap();
    git.file_limit = "32".into(); // At most 32 KiB, below the incoming pack size.
    let error = git.acquire(None).await.unwrap_err();
    assert!(
        error.to_string().contains("fetch package commit"),
        "{error:#}"
    );
}

#[tokio::test]
async fn running_child_is_cancelled_before_capture_returns() {
    let scratch = Scratch::new().unwrap();
    let mut child = Command::new("/bin/sh");
    child
        .current_dir(scratch.path())
        .args(["-c", "printf '%s' \"$$\" > pid; : > started; exec sleep 30"]);
    let stop = CancellationToken::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    let started = async {
        while !scratch.path().join("started").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        stop.cancel();
    };
    let result = tokio::time::timeout_at(deadline, async {
        tokio::join!(
            capture(child, "test cancellation", 0, deadline, &stop),
            started
        )
        .0
    })
    .await
    .unwrap();
    assert!(result.unwrap_err().to_string().contains("cancelled"));
    let pid = fs::read_to_string(scratch.path().join("pid"))
        .unwrap()
        .parse::<i32>()
        .unwrap();
    let status = rustix::process::waitpid(Pid::from_raw(pid), rustix::process::WaitOptions::NOHANG);
    assert_eq!(status.unwrap_err(), rustix::io::Errno::CHILD);
}
