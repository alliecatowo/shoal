use super::*;

fn allows(grant: &str, path: &Path) -> bool {
    path_grant(grant, path)
}

#[test]
fn single_star_does_not_cross_path_separators() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let g = format!("{}/work/*.txt", root.display());
    assert!(allows(&g, &root.join("work/a.txt")));
    assert!(!allows(&g, &root.join("work/sub/deep.txt")));
    let rec = format!("{}/work/**", root.display());
    assert!(allows(&rec, &root.join("work/sub/deep.txt")));
}

#[cfg(unix)]
#[test]
fn symlink_out_of_a_grant_does_not_satisfy_it() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("work")).unwrap();
    std::fs::create_dir_all(root.join("secret")).unwrap();
    std::os::unix::fs::symlink(root.join("secret"), root.join("work/link")).unwrap();
    let g = format!("{}/work/**", root.display());
    assert!(allows(&g, &root.join("work/new.txt")));
    assert!(!allows(&g, &root.join("work/link/key")));
}

#[cfg(unix)]
#[test]
fn dot_dot_after_a_symlink_is_resolved_physically() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("work/sub")).unwrap();
    std::fs::create_dir_all(root.join("outside/dir")).unwrap();
    std::os::unix::fs::symlink(root.join("outside/dir"), root.join("work/link")).unwrap();
    let g = format!("{}/work/**", root.display());
    // The OS opens `outside/secret`, not `work/secret`.
    assert!(!allows(&g, &root.join("work/link/../secret")));
    assert!(!allows(&g, &root.join("work/sub/../link/../new")));
    assert!(allows(&g, &root.join("work/sub/../ok.txt")));
}

#[cfg(unix)]
#[test]
fn dangling_and_looping_symlinks_do_not_satisfy_a_grant() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("work")).unwrap();
    std::os::unix::fs::symlink(root.join("not-yet"), root.join("work/abs")).unwrap();
    std::os::unix::fs::symlink("../also-not-yet", root.join("work/rel")).unwrap();
    std::os::unix::fs::symlink("loop", root.join("work/loop")).unwrap();
    std::os::unix::fs::symlink("new.txt", root.join("work/inside")).unwrap();
    let g = format!("{}/work/**", root.display());
    assert!(!allows(&g, &root.join("work/abs")));
    assert!(!allows(&g, &root.join("work/rel")));
    assert!(!allows(&g, &root.join("work/loop")));
    assert!(allows(&g, &root.join("work/inside")));
}

#[test]
fn mid_path_wildcards_narrow_os_roots() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    for n in ["b1/c", "b2/c", "other/c"] {
        std::fs::create_dir_all(root.join(n)).unwrap();
    }
    let roots = grant_roots(&[format!("{}/b*/c", root.display())]);
    assert_eq!(roots, vec![root.join("b1/c"), root.join("b2/c")]);
    // a trailing wildcard still lowers to its directory
    let roots = grant_roots(&[format!("{}/b1/*.txt", root.display())]);
    assert_eq!(roots, vec![root.join("b1")]);
}

#[test]
fn proc_spawn_pin_compares_resolved_paths_not_basename() {
    assert!(spawn_pin_matches("true", "", "true"));
    assert!(spawn_pin_matches("true", "", "/usr/bin/true"));
    assert!(!spawn_pin_matches("true", "", "/home/agent/work/true"));
    assert!(!spawn_pin_matches("true", "", "./true"));
    assert!(spawn_pin_matches("/opt/tool/run", "", "/opt/tool/run"));
    assert!(!spawn_pin_matches("/opt/tool/run", "", "/tmp/run"));
    assert!(spawn_pin_matches("abc123", "abc123", "/anywhere/x"));
}
