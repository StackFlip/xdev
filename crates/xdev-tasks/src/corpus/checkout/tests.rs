use super::*;
use crate::corpus::manifest::{Kind, Mode};

struct Fixture {
    root: tempfile::TempDir,
    host: Host,
    app: App,
    latest: String,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().canonicalize().unwrap();
        let host = Host {
            directory: directory.clone(),
            env: [
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("HOME".into(), directory.display().to_string()),
                ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
                ("GIT_ALLOW_PROTOCOL".into(), "file".into()),
            ]
            .into(),
        };
        let source = host.directory.join("source");
        fs::create_dir(&source).unwrap();
        let git = Git {
            host: &host,
            timeout: 10,
        };
        let run = |args: &[&str]| git.git(&source, 10, args).unwrap();
        run(&["init", "--quiet"]);
        run(&["config", "user.name", "Fixture"]);
        run(&["config", "user.email", "fixture@example.invalid"]);
        run(&["config", "uploadpack.allowFilter", "true"]);
        for name in ["mobile", "other"] {
            fs::create_dir(source.join(name)).unwrap();
            fs::write(source.join(name).join("file"), "pinned").unwrap();
        }
        let commit = |msg: &str| {
            run(&["add", "."]);
            run(&["commit", "-qm", msg]);
            run(&["rev-parse", "HEAD"])
        };
        let pin = commit("pinned");
        fs::write(source.join("mobile/file"), "latest").unwrap();
        let latest = commit("latest");
        let app = App {
            id: "C01".into(),
            name: String::new(),
            repository: format!("file://{}", source.display()),
            subdir: String::new(),
            commit: pin,
            kind: Kind::Expo,
            mode: Mode::Pass,
            tier: 1,
            aux_tools: vec![],
        };
        Self {
            root,
            host,
            app,
            latest,
        }
    }
    fn repo(&self) -> PathBuf {
        self.host.directory.join("sweep/repos/C01")
    }
    fn git(&self) -> Git<'_> {
        Git {
            host: &self.host,
            timeout: 10,
        }
    }
    fn checkout(&self, pinned: bool) -> Result<Checkout> {
        self.git()
            .sweep(&self.host.directory.join("sweep"), &self.app, pinned)
    }
}

#[test]
fn fetches_only_pin_and_reuses_it_offline() {
    let f = Fixture::new();
    let c = f.checkout(true).unwrap();
    assert_eq!(c.head, f.app.commit);
    assert_eq!(
        fs::read_to_string(c.project.as_ref().unwrap().join("mobile/file")).unwrap(),
        "pinned"
    );
    assert_eq!(
        f.git().git(&f.repo(), 10, &["rev-list", "--all"]).unwrap(),
        f.app.commit
    );
    fs::rename(f.root.path().join("source"), f.root.path().join("offline")).unwrap();
    assert_eq!(f.checkout(true).unwrap(), c);
}
#[test]
fn sparse_pin() {
    let mut f = Fixture::new();
    f.app.subdir = "mobile".into();
    let c = f.checkout(true).unwrap();
    assert_eq!(c.head, f.app.commit);
    assert_eq!(
        fs::read_to_string(c.project.unwrap().join("file")).unwrap(),
        "pinned"
    );
    assert!(!f.repo().join("other").exists());
}
#[test]
fn can_pin_an_existing_unpinned_sweep() {
    let mut f = Fixture::new();
    f.app.subdir = "mobile".into();
    let mut c = f.checkout(false).unwrap();
    assert_eq!(c.head, f.latest);
    let file = c.project.as_ref().unwrap().join("file");
    assert_eq!(fs::read_to_string(&file).unwrap(), "latest");
    assert!(!f.repo().join("other").exists());
    c.head.clone_from(&f.app.commit);
    assert_eq!(f.checkout(true).unwrap(), c);
    assert_eq!(fs::read_to_string(file).unwrap(), "pinned");
}
#[test]
fn pin_change_preserves_local_edits() {
    let f = Fixture::new();
    let edited = f
        .checkout(false)
        .unwrap()
        .project
        .unwrap()
        .join("mobile/file");
    fs::write(&edited, "local edit").unwrap();
    assert!(
        f.checkout(true)
            .unwrap_err()
            .to_string()
            .contains("modified checkout")
    );
    assert_eq!(f.git().head(&f.repo()), f.latest);
    assert_eq!(fs::read_to_string(edited).unwrap(), "local edit");
}
#[test]
fn unavailable_pin_does_not_publish_a_checkout_or_fall_back_to_head() {
    let mut f = Fixture::new();
    f.app.commit = "a".repeat(40);
    assert!(f.checkout(true).is_err());
    assert!(!f.repo().exists());
    assert_eq!(f.checkout(false).unwrap().head, f.latest);
    assert!(f.checkout(true).is_err());
    assert_eq!(f.git().head(&f.repo()), f.latest);
}

#[test]
fn option_like_values_stay_operands() {
    let mut f = Fixture::new();
    f.app.subdir = "--no-cone".into();
    let checkout = f.checkout(true).unwrap();
    assert_eq!(checkout.head, f.app.commit);
    assert_eq!(
        f.git()
            .git(&f.repo(), 10, &["config", "core.sparseCheckoutCone"])
            .unwrap(),
        "true"
    );
    f.app.commit = "--help".into();
    assert_eq!(
        f.checkout(true).unwrap_err().to_string(),
        "expected a 40-character commit SHA"
    );
    let mut other = Fixture::new();
    other.app.repository = "--help".into();
    for pinned in [true, false] {
        assert!(other.checkout(pinned).is_err());
        assert!(!other.repo().exists());
    }
}
