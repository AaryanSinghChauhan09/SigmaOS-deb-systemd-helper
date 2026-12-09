//! Integration tests for the deb-systemd-helper port.
//! Env vars are process-wide, so all tests serialize on ENV_LOCK.

use sigmaos_deb_systemd_helper as dsh;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct Fixture {
    root: PathBuf,
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let guard = ENV_LOCK.lock().unwrap();
        let root = std::env::temp_dir().join(format!(
            "dsh-test-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        for d in [
            "lib/systemd/system",
            "etc/systemd/system",
            "usr/lib/systemd/system",
            "var/lib/systemd",
        ] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        std::env::set_var("DPKG_ROOT", &root);
        std::env::set_var("DPKG_MAINTSCRIPT_PACKAGE", "testpkg");
        std::env::remove_var("_DEB_SYSTEMD_HELPER_DEBUG");
        std::env::remove_var("_DEB_SYSTEMD_HELPER_PURGE");
        Fixture {
            root,
            _guard: guard,
        }
    }

    fn unit(&self, name: &str, content: &str) {
        fs::write(self.root.join("lib/systemd/system").join(name), content).unwrap();
    }

    fn run(&self, args: &[&str]) -> i32 {
        dsh::run_default(
            &args.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            "deb-systemd-helper",
        )
    }

    fn link_target(&self, rel: &str) -> Option<String> {
        fs::read_link(self.root.join(rel))
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
    }

    fn exists(&self, rel: &str) -> bool {
        self.root.join(rel).symlink_metadata().is_ok()
    }

    fn state_file(&self, unit: &str) -> String {
        let p = self
            .root
            .join("var/lib/systemd/deb-systemd-helper-enabled")
            .join(format!("{unit}.dsh-also"));
        fs::read_to_string(p).unwrap_or_default()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::env::remove_var("DPKG_ROOT");
        std::env::remove_var("DPKG_MAINTSCRIPT_PACKAGE");
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn enable_creates_wants_links_and_state() {
    let f = Fixture::new("enable");
    f.unit("foo.service", "[Unit]\nWantedBy=multi-user.target\n");
    let rc = f.run(&["enable", "foo.service"]);
    assert_eq!(rc, 0);
    assert_eq!(
        f.link_target("etc/systemd/system/multi-user.target.wants/foo.service")
            .as_deref(),
        Some("/lib/systemd/system/foo.service")
    );
    assert!(f
        .state_file("foo.service")
        .contains("/etc/systemd/system/multi-user.target.wants/foo.service"));
    assert!(
        f.exists("var/lib/systemd/deb-systemd-helper-enabled/multi-user.target.wants/foo.service")
    );
}

#[test]
fn enable_also_closure_and_alias() {
    let f = Fixture::new("also");
    f.unit(
        "foo.service",
        "[Unit]\nWantedBy=multi-user.target\nAlso=bar.service\nAlias=foo-alt.service\n",
    );
    f.unit(
        "bar.service",
        "[Unit]\nWantedBy=multi-user.target\nRequiredBy=network.target\n",
    );
    let rc = f.run(&["enable", "foo.service"]);
    assert_eq!(rc, 0);
    assert!(f.exists("etc/systemd/system/multi-user.target.wants/foo.service"));
    assert!(f.exists("etc/systemd/system/multi-user.target.wants/bar.service"));
    assert!(f.exists("etc/systemd/system/network.target.requires/bar.service"));
    assert!(f.exists("etc/systemd/system/foo-alt.service"));
    let state = f.state_file("foo.service");
    assert!(state.contains("bar.service"));
    assert!(state.contains("foo-alt.service"));
}

#[test]
fn is_enabled_and_was_enabled() {
    let f = Fixture::new("query");
    f.unit("foo.service", "[Unit]\nWantedBy=multi-user.target\n");
    // was-enabled on a never-enabled unit reports enabled (empty state) —
    // verified against the reference implementation.
    let rc = f.run(&["was-enabled", "foo.service"]);
    assert_eq!(rc, 0);
    let rc = f.run(&["debian-installed", "foo.service"]);
    assert_eq!(rc, 1);
    f.run(&["enable", "foo.service"]);
    let rc = f.run(&["is-enabled", "foo.service"]);
    assert_eq!(rc, 0);
    let rc = f.run(&["debian-installed", "foo.service"]);
    assert_eq!(rc, 0);
    f.run(&["disable", "foo.service"]);
    let rc = f.run(&["is-enabled", "foo.service"]);
    assert_eq!(rc, 1);
    // state file remains after non-purge disable
    let rc = f.run(&["debian-installed", "foo.service"]);
    assert_eq!(rc, 0);
}

#[test]
fn disable_removes_links_then_purge_removes_state() {
    let f = Fixture::new("purge");
    f.unit("foo.service", "[Unit]\nWantedBy=multi-user.target\n");
    f.run(&["enable", "foo.service"]);
    f.run(&["disable", "foo.service"]);
    assert!(!f.exists("etc/systemd/system/multi-user.target.wants/foo.service"));
    assert!(f.exists("var/lib/systemd/deb-systemd-helper-enabled/foo.service.dsh-also"));
    f.run(&["enable", "foo.service"]);
    f.run(&["purge", "foo.service"]);
    assert!(!f.exists("var/lib/systemd/deb-systemd-helper-enabled/foo.service.dsh-also"));
}

#[test]
fn mask_unmask_cycle() {
    let f = Fixture::new("mask");
    f.unit("foo.service", "[Unit]\nDescription=x\n");
    f.run(&["mask", "foo.service"]);
    assert_eq!(
        f.link_target("etc/systemd/system/foo.service").as_deref(),
        Some("/dev/null")
    );
    assert!(f.exists("var/lib/systemd/deb-systemd-helper-masked/foo.service"));
    f.run(&["unmask", "foo.service"]);
    assert!(!f.exists("etc/systemd/system/foo.service"));
    assert!(!f.exists("var/lib/systemd/deb-systemd-helper-masked/foo.service"));
}

#[test]
fn mask_existing_regular_file_is_noop() {
    let f = Fixture::new("maskfile");
    f.unit("bar.service", "[Unit]\n");
    fs::write(f.root.join("etc/systemd/system/bar.service"), "data").unwrap();
    f.run(&["mask", "bar.service"]);
    assert_eq!(
        fs::read_to_string(f.root.join("etc/systemd/system/bar.service")).unwrap(),
        "data"
    );
}

#[test]
fn template_default_instance() {
    let f = Fixture::new("tmpl");
    f.unit(
        "tmpl@.service",
        "[Unit]\nWantedBy=multi-user.target\nDefaultInstance=inst\n",
    );
    let rc = f.run(&["enable", "tmpl@.service"]);
    assert_eq!(rc, 0);
    assert!(f.exists("etc/systemd/system/multi-user.target.wants/tmpl@inst.service"));
}

#[test]
fn user_instance_uses_user_dirs() {
    let f = Fixture::new("user");
    fs::create_dir_all(f.root.join("lib/systemd/user")).unwrap();
    fs::write(
        f.root.join("lib/systemd/user/u.service"),
        "[Unit]\nWantedBy=default.target\n",
    )
    .unwrap();
    let rc = f.run(&["--user", "enable", "u.service"]);
    assert_eq!(rc, 0);
    assert!(f.exists("etc/systemd/user/default.target.wants/u.service"));
    assert!(f.exists("var/lib/systemd/deb-systemd-user-helper-enabled/u.service.dsh-also"));
}

#[test]
fn update_state_records_closure() {
    let f = Fixture::new("upstate");
    f.unit("a.service", "[Unit]\nWantedBy=a.target\nAlso=b.service\n");
    f.unit(
        "b.service",
        "[Unit]\nWantedBy=b.target\nAlso=a.service c.service\n",
    );
    f.unit("c.service", "[Unit]\nWantedBy=c.target\nAlso=b.service\n");
    f.run(&["enable", "a.service"]);
    f.run(&["update-state", "a.service"]);
    let state = f.state_file("a.service");
    assert!(state.lines().count() >= 3);
}

#[test]
fn no_args_and_unknown_action() {
    let f = Fixture::new("args");
    let rc = f.run(&[]);
    assert_eq!(rc, 0);
    let rc = f.run(&["bogus-action", "x.service"]);
    assert_eq!(rc, 0);
}
