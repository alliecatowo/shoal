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

fn run_with(policy: &str, cwd: &Path, src: &str) -> crate::value::VResult<crate::value::Value> {
    let mut evaluator = Evaluator::new(cwd.to_owned());
    evaluator.set_leash_policy(Policy::from_toml(policy).unwrap(), "agent");
    evaluator.eval_program(&crate::syntax::parse(src).unwrap())
}

#[test]
fn mkdir_parents_creates_nothing_outside_the_grant() {
    let t = tree();
    let policy = format!(
        "[principal.agent.fs]\nwrite=['{0}/a/b/**']\n",
        t.root.join("work").display()
    );
    let error = run_with(&policy, &t.root.join("work"), "mkdir -p a/b/c").unwrap_err();
    assert_eq!(error.code, "leash_denied", "{error:?}");
    assert!(!t.root.join("work/a").exists());
    fs::create_dir_all(t.root.join("work/a/b")).unwrap();
    run_with(&policy, &t.root.join("work"), "mkdir -p a/b/c/d").unwrap();
    assert!(t.root.join("work/a/b/c/d").is_dir());
}

/// A grant can skip a level, so the whole chain is judged before the first
/// directory is made.
#[test]
fn mkdir_parents_creates_nothing_when_a_middle_level_is_ungranted() {
    let t = tree();
    let work = t.root.join("work");
    let policy = format!(
        "[principal.agent.fs]\nwrite=['{0}/a', '{0}/a/b/c']\n",
        work.display()
    );
    let error = run_with(&policy, &work, "mkdir -p a/b/c").unwrap_err();
    assert_eq!(error.code, "leash_denied", "{error:?}");
    assert!(!work.join("a").exists());
}

#[test]
fn canonicalize_does_not_reveal_an_ungranted_link_target() {
    let t = tree();
    symlink(t.root.join("outside/secret"), t.root.join("work/file")).unwrap();
    symlink(t.root.join("outside"), t.root.join("work/dir")).unwrap();
    symlink(t.root.join("outside/missing"), t.root.join("work/dangling")).unwrap();
    let policy = policy(&t);
    let guard = GuardedFs::new(&policy, "agent", Purpose::Mutate);
    for name in ["work/file", "work/dir/secret", "work/dangling", "work/dir"] {
        let error = guard.canonicalize(&t.root.join(name)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{name}");
        assert!(!error.to_string().contains("outside"), "{error}");
    }
    assert_eq!(
        guard.canonicalize(&t.root.join("work/sub/../ok")).unwrap(),
        t.root.join("work/ok")
    );
    assert_eq!(
        guard
            .canonicalize(&t.root.join("work/new"))
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    // Nor whether anything exists where no grant leads.
    for name in ["outside/secret", "outside/missing"] {
        let error = guard.canonicalize(&t.root.join(name)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{name}");
    }
}

#[test]
fn a_mid_glob_grant_leads_through_its_directories() {
    let t = tree();
    let policy = Policy::from_toml(&format!(
        "[principal.agent.fs]\ndelete=['{}/*/tmp/*']\n",
        t.root.display()
    ))
    .unwrap();
    for (path, expected) in [
        ("work", true),
        ("work/tmp", true),
        ("work/tmp/x", true),
        ("work/other", false),
        ("work/tmp/x/y", false),
        ("work/tmp/x/y/z", false),
    ] {
        assert_eq!(
            policy.leads_to_grant("agent", &t.root.join(path)),
            expected,
            "{path}"
        );
    }
}

/// Copying to a new name canonicalizes the grant's own root, which a `/**`
/// grant does not match.
#[test]
fn copy_to_a_new_name_works_with_only_a_subtree_grant() {
    let t = tree();
    let policy = format!(
        "[principal.agent.fs]\nread=['{0}/**']\nwrite=['{0}/**']\n",
        t.root.join("work").display()
    );
    run_with(&policy, &t.root.join("work"), "cp ok new").unwrap();
    assert!(t.root.join("work/new").is_file());
}

#[test]
fn rm_metadata_needs_a_grant_outside_its_own_trash() {
    let t = tree();
    let policy = policy(&t);
    let outside = t.root.join("outside");
    let trash = t.root.join("trash");
    let session = trash.join("session");
    fs::create_dir_all(&session).unwrap();
    symlink(&outside, trash.join("link")).unwrap();
    let mut guard = GuardedFs::new(&policy, "agent", Purpose::Remove);
    guard.allow_trash([trash.clone()]);
    for escape in [
        "outside/secret",
        "trash/../outside/secret",
        "trash/link/secret",
    ] {
        let path = t.root.join(escape);
        for result in [
            guard.symlink_metadata(&path).map(drop),
            guard.metadata(&path).map(drop),
        ] {
            let kind = result.unwrap_err().kind();
            assert_eq!(kind, io::ErrorKind::PermissionDenied, "{escape}");
        }
    }
    assert!(guard.read_dir_prefix(&outside, 8).is_err());
    assert!(guard.read_dir_prefix(&trash.join("link"), 8).is_err());
    // A directory named like a trash elsewhere is not one of these.
    let planted = outside.join(".shoal-trash-test");
    fs::create_dir(&planted).unwrap();
    assert!(guard.symlink_metadata(&planted).is_err());

    guard.symlink_metadata(&session).unwrap();
    guard.metadata(&session).unwrap();
    guard.canonicalize(&session).unwrap();
    assert_eq!(guard.read_dir_prefix(&trash, 1).unwrap().len(), 1);
}

/// Reached by `cp` under a umask that withholds owner read, or over a
/// write-only destination where listing attributes needs no read access.
#[test]
fn set_permissions_needs_no_access_under_the_current_mode() {
    use std::os::unix::fs::PermissionsExt as _;

    let t = tree();
    let policy = policy(&t);
    let guard = GuardedFs::new(&policy, "agent", Purpose::Mutate);
    let file = t.root.join("work/ok");
    for before in [0o200, 0o000] {
        fs::set_permissions(&file, fs::Permissions::from_mode(before)).unwrap();
        guard
            .set_permissions(&file, fs::Permissions::from_mode(0o640))
            .unwrap();
        let mode = fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640, "from {before:o}");
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn the_proc_chmod_fallback_needs_no_open_and_follows_no_link() {
    use std::os::unix::fs::PermissionsExt as _;

    let t = tree();
    let file = t.root.join("work/ok");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    let entry = at::Entry::pin(&file).unwrap();
    entry
        .chmod_pinned(&fs::Permissions::from_mode(0o640))
        .unwrap();
    let mode = fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o640);
    symlink(&file, t.root.join("work/file")).unwrap();
    let link = at::Entry::pin(&t.root.join("work/file")).unwrap();
    assert!(
        link.chmod_pinned(&fs::Permissions::from_mode(0o777))
            .is_err()
    );
}

/// A link swapped in at the final component is not followed.
#[test]
fn chmod_does_not_follow_a_link() {
    use std::os::unix::fs::PermissionsExt as _;

    let t = tree();
    let secret = t.root.join("outside/secret");
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&secret, t.root.join("work/file")).unwrap();
    let entry = at::Entry::pin(&t.root.join("work/file")).unwrap();
    // Linux refuses; macOS changes the link itself.
    let _ = entry.chmod(&fs::Permissions::from_mode(0o777));
    let mode = fs::metadata(&secret).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

/// `rm` spends `fs.delete`; it must not need `fs.read` as well.
#[test]
fn rm_works_with_only_a_delete_grant() {
    let t = tree();
    let work = t.root.join("work");
    fs::create_dir_all(work.join("dir/inner")).unwrap();
    for name in ["a", "b", "literal"] {
        fs::write(work.join(name), name).unwrap();
    }
    symlink(t.root.join("outside/secret"), work.join("link")).unwrap();
    let subtree = format!("[principal.agent.fs]\ndelete=['{}/**']\n", work.display());
    for src in [
        "rm a",
        "rm --permanent b",
        "rm link",
        "rm -r dir",
        "rm -r --permanent sub",
    ] {
        run_with(&subtree, &work, src).unwrap_or_else(|error| panic!("{src}: {error:?}"));
    }
    let literal = format!(
        "[principal.agent.fs]\ndelete=['{}/literal']\n",
        work.display()
    );
    run_with(&literal, &work, "rm literal").unwrap();
    for name in ["a", "b", "link", "dir", "sub", "literal"] {
        assert!(fs::symlink_metadata(work.join(name)).is_err(), "{name}");
    }
    assert!(t.root.join("outside/secret").exists());
}

/// `work/` with a link to the outside file and one to the outside directory.
fn linked_tree() -> Tree {
    let t = tree();
    symlink(t.root.join("outside/secret"), t.root.join("work/file")).unwrap();
    symlink(t.root.join("outside"), t.root.join("work/dir")).unwrap();
    symlink(t.root.join("outside/new"), t.root.join("work/dangling")).unwrap();
    t
}

#[test]
fn redirects_and_save_refuse_links_that_leave_the_grant() {
    let t = linked_tree();
    for src in [
        "echo x > file",
        "echo x >> file",
        "echo x > dangling",
        "echo x > dir/new",
        "\"x\".save(path(\"file\"))",
        "\"x\".append(path(\"file\"))",
        "\"x\".save(path(\"dangling\"))",
        "save(path(\"dir/secret\"), \"x\")",
    ] {
        assert_denied(&t, src);
    }
    assert_eq!(
        fs::read_to_string(t.root.join("outside/secret")).unwrap(),
        "secret\n"
    );
    assert!(!t.root.join("outside/new").exists());
}

/// Refused before the command runs, not after it has had its effects.
#[test]
fn process_redirects_are_refused_before_the_spawn() {
    let t = linked_tree();
    assert_denied(&t, "^touch ran > file");
    assert_denied(&t, "^wc < file");
    assert!(!t.root.join("work/ran").exists());
}

#[test]
fn path_reads_sources_and_modules_refuse_links_that_leave_the_grant() {
    let t = linked_tree();
    fs::write(t.root.join("outside/m.shl"), "export let answer = 1\n").unwrap();
    symlink(t.root.join("outside/m.shl"), t.root.join("work/m.shl")).unwrap();
    for src in [
        "path(\"file\").read",
        "path(\"file\").read_bytes",
        "path(\"dir/secret\").lines",
        "path(\"dir/secret\").size",
        "path(\"dir/secret\").modified",
        "path(\"dir/secret\").exists",
        "path(\"file\").is_file",
        "source m.shl",
        "use ./m",
        "tail(\"file\", from_start: true)",
        "watch(\"dir\")",
    ] {
        assert_denied(&t, src);
    }
}

#[test]
fn globs_do_not_list_outside_the_grant() {
    let t = linked_tree();
    for src in [
        "echo dir/*",
        "cat dir/sec*",
        "glob(\"dir/*\").len()",
        "glob(\"../outside/*\").len()",
    ] {
        assert_denied(&t, src);
    }
    run(&t, "glob(\"*\").len()").unwrap();
    run(&t, "cat o*").unwrap();
}

#[test]
fn granted_redirects_reads_and_modules_still_work() {
    let t = tree();
    fs::write(t.root.join("work/m.shl"), "export let answer = 1\n").unwrap();
    for src in [
        "echo one > new",
        "echo two >> new",
        "\"three\".save(path(\"other\"))",
        "\"four\".append(path(\"other\"))",
        "path(\"new\").read",
        "path(\"ok\").exists",
        "path(\"absent\").exists",
        "source m.shl",
        "use ./m",
        "tail(\"ok\")",
        "watch(\"sub\")",
    ] {
        run(&t, src).unwrap_or_else(|error| panic!("{src}: {error:?}"));
    }
    assert_eq!(
        fs::read_to_string(t.root.join("work/new")).unwrap(),
        "one\ntwo\n"
    );
}

/// `undo` needs the prior bytes even from a principal that cannot read them.
#[test]
fn a_write_only_overwrite_can_still_be_snapshotted() {
    let t = tree();
    let work = t.root.join("work");
    let policy = Policy::from_toml(&format!(
        "[principal.agent.fs]\nread=[]\nwrite=['{0}/**']\ndelete=[]\n",
        work.display()
    ))
    .unwrap();
    symlink(t.root.join("outside/secret"), work.join("file")).unwrap();
    let guard = GuardedFs::new(&policy, "agent", Purpose::Mutate);
    assert_eq!(
        guard.read_bounded_stable(&work.join("ok"), 64).unwrap(),
        b"inside\n"
    );
    assert!(guard.read_bounded_stable(&work.join("file"), 64).is_err());
    assert!(guard.open_read(&work.join("ok")).is_err());
}
