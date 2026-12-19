use super::*;
use crate::eval::Evaluator;
use std::os::unix::fs::symlink;

struct Tree {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

/// `work/` is granted, `outside/` is not.
fn tree() -> Tree {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::create_dir_all(root.join("work/sub")).unwrap();
    fs::create_dir_all(root.join("outside")).unwrap();
    fs::write(root.join("work/ok"), "inside\n").unwrap();
    fs::write(root.join("outside/secret"), "secret\n").unwrap();
    Tree { _dir: dir, root }
}

fn policy(t: &Tree) -> Policy {
    let work = t.root.join("work");
    let work = work.display();
    Policy::from_toml(&format!(
        "[principal.agent.fs]\nread=['{work}', '{work}/**']\n\
         write=['{work}', '{work}/**']\ndelete=['{work}/**']\n"
    ))
    .unwrap()
}

fn run(t: &Tree, src: &str) -> crate::value::VResult<crate::value::Value> {
    let mut evaluator = Evaluator::new(t.root.join("work"));
    evaluator.set_leash_policy(policy(t), "agent");
    evaluator.eval_program(&crate::syntax::parse(src).unwrap())
}

fn assert_denied(t: &Tree, src: &str) {
    match run(t, src) {
        Err(error) => assert_eq!(error.code, "leash_denied", "{src}: {error:?}"),
        Ok(value) => panic!("{src}: allowed, returned {value:?}"),
    }
}

/// No plan is consulted here, as when the link appears after planning.
#[test]
fn read_builtins_refuse_links_that_leave_the_grant() {
    let t = tree();
    symlink(t.root.join("outside/secret"), t.root.join("work/file")).unwrap();
    symlink(t.root.join("outside"), t.root.join("work/dir")).unwrap();
    for src in [
        "cat file",
        "head file",
        "cat dir/secret",
        "head dir/secret",
        "stat dir/secret",
        "ls dir/secret",
        "cat ../outside/secret",
        "cat sub/../dir/secret",
    ] {
        assert_denied(&t, src);
    }
}

#[test]
fn listing_a_link_to_an_outside_directory_does_not_list_its_target() {
    let t = tree();
    symlink(t.root.join("outside"), t.root.join("work/dir")).unwrap();
    let shown = format!("{:?}", run(&t, "ls dir").unwrap());
    assert!(!shown.contains("secret"), "{shown}");
}

#[test]
fn granted_reads_still_work_through_inside_links() {
    let t = tree();
    symlink("ok", t.root.join("work/alias")).unwrap();
    symlink("sub", t.root.join("work/subalias")).unwrap();
    for src in [
        "cat ok",
        "cat alias",
        "head alias",
        "ls",
        "ls subalias",
        "stat alias",
    ] {
        run(&t, src).unwrap_or_else(|error| panic!("{src}: {error:?}"));
    }
}

#[test]
fn unrestricted_principals_are_not_guarded() {
    let t = tree();
    symlink(t.root.join("outside/secret"), t.root.join("work/file")).unwrap();
    let mut evaluator = Evaluator::new(t.root.join("work"));
    evaluator.set_leash_policy(Policy::permissive("human"), "human");
    evaluator
        .eval_program(&crate::syntax::parse("cat file").unwrap())
        .unwrap();
}

#[test]
fn unknown_principals_are_denied() {
    let t = tree();
    let mut evaluator = Evaluator::new(t.root.join("work"));
    evaluator.set_leash_policy(policy(&t), "stranger");
    let error = evaluator
        .eval_program(&crate::syntax::parse("cat ok").unwrap())
        .unwrap_err();
    assert_eq!(error.code, "leash_denied");
}

/// The swap between check and open: the pinned walk must not follow a link
/// that was not there when the path was resolved.
#[test]
fn pinned_open_refuses_a_link_in_any_component() {
    let t = tree();
    symlink(t.root.join("outside"), t.root.join("work/dir")).unwrap();
    symlink(t.root.join("outside/secret"), t.root.join("work/file")).unwrap();
    for path in ["work/dir/secret", "work/file"] {
        let opened = at::Entry::pin(&t.root.join(path)).and_then(|e| e.open(libc::O_RDONLY));
        assert!(opened.is_err(), "{path} was followed");
    }
    let dir = at::Entry::pin(&t.root.join("work/dir")).unwrap();
    assert!(dir.read_dir(|_| Ok(true)).is_err());
}

#[test]
fn a_writerless_fifo_is_refused_instead_of_blocking() {
    let t = tree();
    let fifo =
        std::ffi::CString::new(t.root.join("work/fifo").as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: `fifo` is a NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    assert!(run(&t, "cat fifo").is_err());
    assert!(run(&t, "head fifo").is_err());
}

#[test]
fn read_guard_follows_read_grants_and_needs_absolute_paths() {
    let t = tree();
    let policy =
        Policy::from_toml("[principal.agent.fs]\nread=['/**']\nwrite=[]\ndelete=[]\n").unwrap();
    assert!(policy.fs_read_unrestricted("agent"));
    assert!(!policy.fs_read_unrestricted("stranger"));
    assert!(
        GuardedFs::new(&policy, "agent", Purpose::Read)
            .symlink_metadata(Path::new("ok"))
            .is_err()
    );
    drop(t);
}

#[test]
fn mutating_builtins_refuse_links_that_leave_the_grant() {
    let t = tree();
    symlink(t.root.join("outside/secret"), t.root.join("work/file")).unwrap();
    symlink(t.root.join("outside"), t.root.join("work/dir")).unwrap();
    symlink(t.root.join("outside/new"), t.root.join("work/dangling")).unwrap();
    for src in [
        "touch file",
        "touch dangling",
        "touch dir/new",
        "mkdir dir/new",
        "mkdir -p dir/a/b",
        "cp ok file",
        "cp ok dangling",
        "cp ok dir/new",
        "cp dir/secret copied",
        "mv dir/secret moved",
        "mv ok dir/new",
        "ln dir/secret hard",
        "ln -s dir/secret soft",
        "ln -s ok dir/soft",
        "rm dir/secret",
        "rm --permanent dir/secret",
        "rm ok dir/secret",
    ] {
        assert_denied(&t, src);
    }
    assert_eq!(
        fs::read_to_string(t.root.join("outside/secret")).unwrap(),
        "secret\n"
    );
    let outside: Vec<_> = fs::read_dir(t.root.join("outside"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(outside, ["secret"]);
    for name in ["copied", "moved", "hard", "soft"] {
        assert!(
            fs::symlink_metadata(t.root.join("work").join(name)).is_err(),
            "{name}"
        );
    }
    assert!(t.root.join("work/ok").exists());
}

#[test]
fn granted_mutations_still_work() {
    let t = tree();
    for src in [
        "touch new",
        "mkdir made",
        "mkdir -p deep/er/est",
        "cp ok copied",
        "cp ok made",
        "cp -r made tree",
        "mv copied moved",
        "ln moved hard",
        "ln -s moved soft",
        "rm soft",
        "rm --permanent hard",
        "rm -r --permanent tree",
        "rm moved",
    ] {
        run(&t, src).unwrap_or_else(|error| panic!("{src}: {error:?}"));
    }
    assert!(t.root.join("work/deep/er/est").is_dir());
    assert!(t.root.join("work/made/ok").is_file());
    assert!(!t.root.join("work/moved").exists());
}

#[test]
fn removing_a_link_removes_only_the_link() {
    let t = tree();
    symlink(t.root.join("outside/secret"), t.root.join("work/file")).unwrap();
    run(&t, "rm --permanent file").unwrap();
    assert!(t.root.join("outside/secret").exists());
}

#[test]
fn write_only_grants_cannot_read_through_mutators() {
    let t = tree();
    let work = t.root.join("work");
    let policy = Policy::from_toml(&format!(
        "[principal.agent.fs]\nwrite=['{0}', '{0}/**']\n",
        work.display()
    ))
    .unwrap();
    for src in ["cp ok copy", "mv ok copy", "ln ok copy", "rm ok", "cat ok"] {
        let mut evaluator = Evaluator::new(work.clone());
        evaluator.set_leash_policy(policy.clone(), "agent");
        let error = evaluator
            .eval_program(&crate::syntax::parse(src).unwrap())
            .unwrap_err();
        assert_eq!(error.code, "leash_denied", "{src}: {error:?}");
    }
    assert!(work.join("ok").exists());
    assert!(!work.join("copy").exists());
}

#[test]
fn writing_to_a_readerless_fifo_is_refused_instead_of_blocking() {
    let t = tree();
    let fifo =
        std::ffi::CString::new(t.root.join("work/fifo").as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: `fifo` is a NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    assert!(run(&t, "cp ok fifo").is_err());
    assert!(run(&t, "touch fifo").is_err());
}
