use super::*;

fn run(src: &str) -> VResult<Value> {
    let program = crate::syntax::parse(src).unwrap_or_else(|e| panic!("parse failed: {e}"));
    eval(&program, std::env::current_dir().unwrap())
}

/// Evaluate `src` capturing everything routed to the statement sink.
fn run_capturing(src: &str) -> (VResult<Value>, Vec<Value>) {
    use std::sync::{Arc, Mutex};
    let program = crate::syntax::parse(src).unwrap_or_else(|e| panic!("parse failed: {e}"));
    let mut ev = Evaluator::new(std::env::current_dir().unwrap());
    let sink: Arc<Mutex<Vec<Value>>> = Arc::default();
    let sink2 = sink.clone();
    ev.set_statement_sink(Box::new(move |v: &Value| {
        sink2.lock().unwrap().push(v.clone())
    }));
    let out = ev.eval_program(&program);
    drop(ev); // release the sink's Arc clone before unwrapping
    let captured = Arc::try_unwrap(sink).unwrap().into_inner().unwrap();
    (out, captured)
}

fn run_in(src: &str, cwd: &Path) -> VResult<Value> {
    let program = crate::syntax::parse(src).unwrap_or_else(|e| panic!("parse failed: {e}"));
    eval(&program, cwd)
}

/// The structured `.out` of a captured command outcome.
fn out_of(v: &Value) -> Value {
    match v {
        Value::Outcome(o) => o.out_value(),
        other => other.clone(),
    }
}

#[test]
fn defect1_nonfinal_and_block_commands_reach_sink() {
    // Non-final top-level statement values pass through to the sink; the
    // final value is returned. Every command now yields an outcome whose
    // `.out` carries the joined echo text (outcome unification, P1a).
    let (out, captured) = run_capturing("echo hi\necho bye");
    assert_eq!(out_of(&out.unwrap()), Value::Str("bye".into()));
    assert_eq!(captured.len(), 1);
    assert_eq!(out_of(&captured[0]), Value::Str("hi".into()));

    // Every iteration of a loop body's bare command reaches the sink.
    let (_out, captured) = run_capturing("for x in [1,2,3] { echo (x) }");
    let texts: Vec<Value> = captured.iter().map(out_of).collect();
    assert_eq!(
        texts,
        vec![
            Value::Str("1".into()),
            Value::Str("2".into()),
            Value::Str("3".into()),
        ]
    );
}

#[test]
fn loop_assignment_branches_do_not_leak_values_to_output() {
    let (out, captured) =
        run_capturing("var total = 0\nfor n in [1, 2, 3] { if n > 0 { total += n } }\ntotal");
    assert_eq!(out.unwrap(), Value::Int(6));
    assert!(captured.is_empty(), "assigned values leaked: {captured:?}");

    let (_out, captured) = run_capturing("for n in [1, 2] { if n > 0 { echo (n) } }");
    assert_eq!(
        captured.iter().map(out_of).collect::<Vec<_>>(),
        vec![Value::Str("1".into()), Value::Str("2".into()),]
    );
}

/// `render.echo` (site/content/internals/configuration-reference.md): [`EchoMode`] gates which non-final
/// top-level statement values route to the statement sink. `Quiet`/
/// `Commands` suppress intermediate pure expressions (`1+1`) but still echo
/// intermediate bare commands; `All` (the default) echoes every
/// intermediate. The final value is always returned to the host, never sunk.
#[test]
fn echo_mode_gates_intermediate_statement_rendering() {
    use std::sync::{Arc, Mutex};
    let run_mode = |src: &str, mode: EchoMode| -> (VResult<Value>, Vec<Value>) {
        let program = crate::syntax::parse(src).unwrap();
        let mut ev = Evaluator::new(std::env::current_dir().unwrap());
        ev.set_echo_mode(mode);
        let sink: Arc<Mutex<Vec<Value>>> = Arc::default();
        let sink2 = sink.clone();
        ev.set_statement_sink(Box::new(move |v: &Value| {
            sink2.lock().unwrap().push(v.clone())
        }));
        let out = ev.eval_program(&program);
        drop(ev);
        (out, Arc::try_unwrap(sink).unwrap().into_inner().unwrap())
    };
    let sunk = |captured: &[Value]| captured.iter().map(out_of).collect::<Vec<_>>();

    // Quiet: the intermediate `1+1` is NOT sunk; the intermediate `echo hi`
    // (a bare command) still is; the final `42` is returned, never sunk.
    let (out, captured) = run_mode("1+1\necho hi\n42", EchoMode::Quiet);
    assert_eq!(out.unwrap(), Value::Int(42));
    assert_eq!(sunk(&captured), vec![Value::Str("hi".into())]);

    // Commands: same intermediate gate as Quiet (only bare commands echo).
    let (out, captured) = run_mode("1+1\necho hi\n42", EchoMode::Commands);
    assert_eq!(out.unwrap(), Value::Int(42));
    assert_eq!(sunk(&captured), vec![Value::Str("hi".into())]);

    // All (the default): every intermediate is sunk — the `1+1` too.
    let (out, captured) = run_mode("1+1\necho hi\n42", EchoMode::All);
    assert_eq!(out.unwrap(), Value::Int(42));
    assert_eq!(
        sunk(&captured),
        vec![Value::Int(2), Value::Str("hi".into())]
    );
}

/// Decision 2: the in-language `config` namespace reads the host-INJECTED
/// snapshot (`set_config`), never a `shoal.toml` walked off the filesystem.
/// So an injected snapshot wins over an on-disk file, and with NO snapshot
/// the answer is `null` (no filesystem fallback) — the kernel-less/test
/// default that keeps `config.get` for an unset key behaving as before.
#[test]
fn config_namespace_reads_injected_snapshot_not_the_filesystem() {
    let dir = tempfile::tempdir().unwrap();
    // An on-disk shoal.toml the OLD filesystem-walking implementation would
    // have read; it must be ignored by both paths below.
    std::fs::write(dir.path().join("shoal.toml"), "greeting = \"from-disk\"\n").unwrap();

    let get = crate::syntax::parse("config.get(\"greeting\")").unwrap();

    // Injected snapshot → `config.get` reads THAT, not the on-disk file.
    let mut ev = Evaluator::new(dir.path().to_path_buf());
    let mut rec = Record::new();
    rec.insert("greeting".into(), Value::Str("from-snapshot".into()));
    ev.set_config(Arc::new(ConfigSnapshot::new(Value::Record(rec))));
    assert_eq!(
        ev.eval_program(&get).unwrap(),
        Value::Str("from-snapshot".into())
    );

    // No snapshot injected → degrades to null; does NOT fall back to the
    // on-disk shoal.toml sitting in the cwd.
    let mut ev2 = Evaluator::new(dir.path().to_path_buf());
    assert_eq!(ev2.eval_program(&get).unwrap(), Value::Null);

    // `config.all()` returns the whole injected snapshot record.
    let all = crate::syntax::parse("config.all()").unwrap();
    let mut ev3 = Evaluator::new(dir.path().to_path_buf());
    let mut rec = Record::new();
    rec.insert("k".into(), Value::Int(7));
    ev3.set_config(Arc::new(ConfigSnapshot::new(Value::Record(rec.clone()))));
    assert_eq!(ev3.eval_program(&all).unwrap(), Value::Record(rec));
}

/// Delegates reads to [`StdFs`], records and refuses every write-shaped
/// call. The recording side makes the integration tests prove that the
/// evaluator actually reached its injected port, rather than merely
/// observing an unrelated error and an absent file.
struct DenyWrites {
    calls: Arc<std::sync::Mutex<Vec<&'static str>>>,
}

impl DenyWrites {
    fn denied<T>(&self, call: &'static str) -> std::io::Result<T> {
        self.calls.lock().unwrap().push(call);
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied by test port",
        ))
    }
}

impl Fs for DenyWrites {
    fn is_real_filesystem(&self) -> bool {
        false
    }

    fn read(&self, path: &std::path::Path) -> std::io::Result<Vec<u8>> {
        StdFs.read(path)
    }
    fn read_to_string(&self, path: &std::path::Path) -> std::io::Result<String> {
        StdFs.read_to_string(path)
    }
    fn open_read(
        &self,
        path: &std::path::Path,
    ) -> std::io::Result<Box<dyn crate::value::ReadSeek + Send>> {
        StdFs.open_read(path)
    }
    fn write(&self, _: &std::path::Path, _: &[u8]) -> std::io::Result<()> {
        self.denied("write")
    }
    fn append(&self, _: &std::path::Path, _: &[u8]) -> std::io::Result<()> {
        self.denied("append")
    }
    fn open_append(&self, _: &std::path::Path) -> std::io::Result<Box<dyn std::io::Write + Send>> {
        self.denied("open_append")
    }
    fn touch(&self, _: &std::path::Path) -> std::io::Result<()> {
        self.denied("touch")
    }
    fn metadata(&self, path: &std::path::Path) -> std::io::Result<std::fs::Metadata> {
        StdFs.metadata(path)
    }
    fn symlink_metadata(&self, path: &std::path::Path) -> std::io::Result<std::fs::Metadata> {
        StdFs.symlink_metadata(path)
    }
    fn read_dir(&self, path: &std::path::Path) -> std::io::Result<Vec<PathBuf>> {
        StdFs.read_dir(path)
    }
    fn create_dir(&self, _: &std::path::Path) -> std::io::Result<()> {
        self.denied("create_dir")
    }
    fn create_dir_all(&self, _: &std::path::Path) -> std::io::Result<()> {
        self.denied("create_dir_all")
    }
    fn remove_file(&self, _: &std::path::Path) -> std::io::Result<()> {
        self.denied("remove_file")
    }
    fn remove_dir_all(&self, _: &std::path::Path) -> std::io::Result<()> {
        self.denied("remove_dir_all")
    }
    fn rename(&self, _: &std::path::Path, _: &std::path::Path) -> std::io::Result<()> {
        self.denied("rename")
    }
    fn copy(&self, _: &std::path::Path, _: &std::path::Path) -> std::io::Result<u64> {
        self.denied("copy")
    }
    fn hard_link(&self, _: &std::path::Path, _: &std::path::Path) -> std::io::Result<()> {
        self.denied("hard_link")
    }
    fn symlink(&self, _: &std::path::Path, _: &std::path::Path) -> std::io::Result<()> {
        self.denied("symlink")
    }
}

fn evaluator_with_denied_writes(
    cwd: PathBuf,
) -> (Evaluator, Arc<std::sync::Mutex<Vec<&'static str>>>) {
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut ev = Evaluator::new(cwd);
    ev.set_fs(Arc::new(DenyWrites {
        calls: calls.clone(),
    }));
    (ev, calls)
}

/// A deliberately hostile host: every effect-shaped port records the attempt
/// and refuses it. Canonical builtin help must succeed for all command heads
/// while this counter remains exactly zero.
#[derive(Default)]
struct HelpDenyFs {
    calls: std::sync::atomic::AtomicUsize,
}

impl HelpDenyFs {
    fn deny<T>(&self) -> std::io::Result<T> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "help touched the filesystem port",
        ))
    }
}

impl Fs for HelpDenyFs {
    fn is_real_filesystem(&self) -> bool {
        false
    }

    fn read(&self, _: &Path) -> std::io::Result<Vec<u8>> {
        self.deny()
    }
    fn read_to_string(&self, _: &Path) -> std::io::Result<String> {
        self.deny()
    }
    fn open_read(&self, _: &Path) -> std::io::Result<Box<dyn crate::value::ReadSeek + Send>> {
        self.deny()
    }
    fn write(&self, _: &Path, _: &[u8]) -> std::io::Result<()> {
        self.deny()
    }
    fn append(&self, _: &Path, _: &[u8]) -> std::io::Result<()> {
        self.deny()
    }
    fn open_append(&self, _: &Path) -> std::io::Result<Box<dyn std::io::Write + Send>> {
        self.deny()
    }
    fn open_write(&self, _: &Path) -> std::io::Result<Box<dyn std::io::Write + Send>> {
        self.deny()
    }
    fn touch(&self, _: &Path) -> std::io::Result<()> {
        self.deny()
    }
    fn metadata(&self, _: &Path) -> std::io::Result<std::fs::Metadata> {
        self.deny()
    }
    fn symlink_metadata(&self, _: &Path) -> std::io::Result<std::fs::Metadata> {
        self.deny()
    }
    fn exists(&self, _: &Path) -> bool {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        false
    }
    fn is_file(&self, _: &Path) -> bool {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        false
    }
    fn is_dir(&self, _: &Path) -> bool {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        false
    }
    fn canonicalize(&self, _: &Path) -> std::io::Result<PathBuf> {
        self.deny()
    }
    fn atomic_replace(&self, _: &Path, _: &[u8]) -> std::io::Result<()> {
        self.deny()
    }
    fn read_dir(&self, _: &Path) -> std::io::Result<Vec<PathBuf>> {
        self.deny()
    }
    fn read_dir_bounded(&self, _: &Path, _: usize) -> std::io::Result<Vec<PathBuf>> {
        self.deny()
    }
    fn read_dir_limited(&self, _: &Path, _: usize, _: usize) -> std::io::Result<Vec<PathBuf>> {
        self.deny()
    }
    fn read_dir_prefix(&self, _: &Path, _: usize) -> std::io::Result<Vec<PathBuf>> {
        self.deny()
    }
    fn create_dir(&self, _: &Path) -> std::io::Result<()> {
        self.deny()
    }
    fn create_dir_all(&self, _: &Path) -> std::io::Result<()> {
        self.deny()
    }
    fn create_private_dir_all(&self, _: &Path) -> std::io::Result<()> {
        self.deny()
    }
    fn remove_file(&self, _: &Path) -> std::io::Result<()> {
        self.deny()
    }
    fn remove_dir_all(&self, _: &Path) -> std::io::Result<()> {
        self.deny()
    }
    fn rename(&self, _: &Path, _: &Path) -> std::io::Result<()> {
        self.deny()
    }
    fn copy(&self, _: &Path, _: &Path) -> std::io::Result<u64> {
        self.deny()
    }
    fn hard_link(&self, _: &Path, _: &Path) -> std::io::Result<()> {
        self.deny()
    }
    fn symlink(&self, _: &Path, _: &Path) -> std::io::Result<()> {
        self.deny()
    }
}

#[derive(Default)]
struct HelpDenyExec(std::sync::atomic::AtomicUsize);

impl crate::eval::ports::Exec for HelpDenyExec {
    fn run(
        &self,
        _: crate::exec::ExecSpec,
        _: &crate::exec::CancelToken,
    ) -> std::io::Result<crate::exec::ExecResult> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "help touched the execution port",
        ))
    }

    fn run_bounded(
        &self,
        _: crate::exec::ExecSpec,
        _: std::time::Duration,
        _: usize,
        _: &crate::exec::CancelToken,
    ) -> std::io::Result<crate::exec::BoundedCommandOutput> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "help touched bounded execution",
        ))
    }
}

#[derive(Default)]
struct HelpDenyClock(std::sync::atomic::AtomicUsize);

impl crate::value::Clock for HelpDenyClock {
    fn now_ns(&self) -> i64 {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        0
    }
}

#[derive(Default)]
struct HelpDenyOpener(std::sync::atomic::AtomicUsize);

impl crate::value::Opener for HelpDenyOpener {
    fn open(&self, _: &Path) -> Result<(), String> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err("help touched the opener port".into())
    }
}

#[test]
fn every_builtin_help_form_is_useful_planned_pure_and_zero_effect() {
    use std::sync::atomic::Ordering;

    for spec in crate::syntax::commands::builtin_specs() {
        for help_flag in ["--help", "-h"] {
            let dir = tempfile::tempdir().unwrap();
            let redirect = dir.path().join("must-not-exist");
            let source = format!(
                "{} {help_flag} hostile-*.input > {} &",
                spec.name,
                redirect.display()
            );
            let program = crate::syntax::parse(&source)
                .unwrap_or_else(|error| panic!("{} help did not parse: {error}", spec.name));
            let fs = Arc::new(HelpDenyFs::default());
            let exec = Arc::new(HelpDenyExec::default());
            let clock = Arc::new(HelpDenyClock::default());
            let opener = Arc::new(HelpDenyOpener::default());
            let mut evaluator = Evaluator::new(dir.path().to_path_buf());
            evaluator.set_fs(fs.clone());
            evaluator.set_exec(exec.clone());
            evaluator.set_clock(clock.clone());
            evaluator.set_opener(opener.clone());
            let captured: Arc<std::sync::Mutex<Vec<Value>>> = Arc::default();
            let sink = captured.clone();
            evaluator.set_statement_sink(Box::new(move |value| {
                sink.lock().unwrap().push(value.clone());
            }));

            let value = evaluator
                .eval_program(&program)
                .unwrap_or_else(|error| panic!("{} help executed: {error:?}", spec.name));
            assert_eq!(value, Value::Null, "{} {help_flag}", spec.name);
            let output = captured.lock().unwrap();
            assert_eq!(output.len(), 1, "{} {help_flag}: {output:?}", spec.name);
            let Value::Str(help) = &output[0] else {
                panic!("{} help was not text: {output:?}", spec.name);
            };
            assert!(help.starts_with(spec.name), "{}: {help}", spec.name);
            for section in ["Usage:", "Options:", "Returns:", "Errors:", "Examples:"] {
                assert!(help.contains(section), "{} help lacks {section}", spec.name);
            }
            drop(output);

            assert_eq!(
                fs.calls.load(Ordering::SeqCst),
                0,
                "{} filesystem",
                spec.name
            );
            assert_eq!(exec.0.load(Ordering::SeqCst), 0, "{} execution", spec.name);
            assert_eq!(clock.0.load(Ordering::SeqCst), 0, "{} clock", spec.name);
            assert_eq!(opener.0.load(Ordering::SeqCst), 0, "{} opener", spec.name);
            assert_eq!(evaluator.take_exit(), None, "{} exit mutation", spec.name);
            assert_eq!(
                evaluator.jobs_snapshot().total,
                0,
                "{} background task",
                spec.name
            );
            assert!(!redirect.exists(), "{} applied its redirect", spec.name);

            let mut planner = Evaluator::new(dir.path().to_path_buf());
            planner.set_fs(fs.clone());
            planner.set_exec(exec.clone());
            planner.set_clock(clock.clone());
            planner.set_opener(opener.clone());
            let plan = planner
                .plan_program(&program)
                .unwrap_or_else(|error| panic!("{} help did not plan: {error:?}", spec.name));
            assert!(
                plan.effects.is_empty(),
                "{} help effects: {:?}",
                spec.name,
                plan.effects
            );
            assert_eq!(
                fs.calls.load(Ordering::SeqCst),
                0,
                "{} planned filesystem",
                spec.name
            );
            assert_eq!(
                exec.0.load(Ordering::SeqCst),
                0,
                "{} planned execution",
                spec.name
            );
            assert_eq!(
                clock.0.load(Ordering::SeqCst),
                0,
                "{} planned clock",
                spec.name
            );
            assert_eq!(
                opener.0.load(Ordering::SeqCst),
                0,
                "{} planned opener",
                spec.name
            );
        }
    }
}

#[test]
fn callable_shadow_wins_over_builtin_help_and_dashdash_ends_help_options() {
    let (result, captured) = run_capturing("fn ls(item: str) { item }\nls --help");
    assert_eq!(result.unwrap(), Value::Null);
    assert!(
        matches!(captured.as_slice(), [Value::Str(help)] if help.contains("item") && !help.contains("typed filesystem metadata")),
        "callable help must win: {captured:?}"
    );

    let call = CmdCall {
        head: "rm".into(),
        args: vec![
            CmdArg::DashDash {
                span: Span::default(),
            },
            CmdArg::FlagLong {
                name: "help".into(),
                value: None,
                span: Span::default(),
            },
        ],
        redirects: vec![],
        env_prefix: vec![],
        background: false,
        trailing: None,
        forced: false,
        span: Span::default(),
    };
    assert!(!crate::eval::command::call_requests_help(&call));
}

/// The Fs-port boundary is enforceable *through the evaluator*: scalar
/// value-method writes resolve to the evaluator's injected port.
#[test]
fn value_method_saves_go_through_the_injected_fs_port() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ev, calls) = evaluator_with_denied_writes(dir.path().to_path_buf());
    let program = crate::syntax::parse(r#""x".save("p")"#).unwrap();
    let err = ev.eval_program(&program).unwrap_err();
    assert_eq!(err.code, "custom");
    assert!(
        err.msg.contains("denied by test port"),
        "the injected port's exact refusal must surface, got {err:?}"
    );
    assert_eq!(&*calls.lock().unwrap(), &["write"]);
    assert!(
        !dir.path().join("p").exists(),
        "the denied write must never reach the real filesystem"
    );
}

/// Stream sinks use the same evaluator injection seam, but exercise the
/// long-lived `open_append` capability rather than whole-buffer `write`.
#[test]
fn stream_saves_go_through_the_injected_fs_port() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ev, calls) = evaluator_with_denied_writes(dir.path().to_path_buf());
    let program = crate::syntax::parse(r#"[1, 2].stream().save("events")"#).unwrap();
    let err = ev.eval_program(&program).unwrap_err();
    assert_eq!(err.code, "custom");
    assert!(err.msg.contains("denied by test port"), "got {err:?}");
    assert_eq!(&*calls.lock().unwrap(), &["open_append"]);
    assert!(!dir.path().join("events").exists());
}

#[test]
fn outcome_unification_builtin_out_and_ok() {
    // A builtin is an outcome: `.out` is its structured result, `.ok` true.
    assert_eq!(run("(echo hi).out").unwrap(), Value::Str("hi".into()));
    assert_eq!(run("(echo hi).ok").unwrap(), Value::Bool(true));
    // Unknown fields forward to `.out` (stat record → `.size`).
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a"), b"xyz").unwrap();
    assert_eq!(run_in("(stat a).size", dir.path()).unwrap(), Value::Size(3));
}

#[test]
fn outcome_unification_and_or_compose_commands() {
    // `echo a && echo b` prints BOTH (P1d): `a` via the sink, `b` returned.
    let (out, captured) = run_capturing("echo a && echo b");
    assert_eq!(out_of(&out.unwrap()), Value::Str("b".into()));
    assert_eq!(
        captured.iter().map(out_of).collect::<Vec<_>>(),
        vec![Value::Str("a".into())]
    );
    // A three-stage chain prints every stage.
    let (out, captured) = run_capturing("echo a && echo b && echo c");
    assert_eq!(out_of(&out.unwrap()), Value::Str("c".into()));
    assert_eq!(
        captured.iter().map(out_of).collect::<Vec<_>>(),
        vec![Value::Str("a".into()), Value::Str("b".into())]
    );
    // `||` recovers from a failed command without raising.
    let out = run("sh { exit 1 } || echo x").unwrap();
    assert_eq!(out_of(&out), Value::Str("x".into()));
}

#[test]
fn outcome_forwards_collection_methods() {
    // `ls` is an outcome; `.where`/`.sort`/`.first(n)`/`.map` forward to its
    // `.out` table (outcome unification P1b + first(n) arity fix).
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("big"), vec![0u8; 2048]).unwrap();
    std::fs::write(dir.path().join("small"), b"x").unwrap();
    let names = run_in("ls.where(.size > 1b).sort(.name).map(.name)", dir.path()).unwrap();
    assert_eq!(names, Value::List(vec![Value::Path("big".into())]));
    // `.first(2)` returns a LIST of two, chainable into `.map`.
    std::fs::write(dir.path().join("mid"), vec![0u8; 4]).unwrap();
    let first_two = run_in("ls.sort(.name).first(2).map(.name)", dir.path()).unwrap();
    assert!(matches!(first_two, Value::List(xs) if xs.len() == 2));
}

#[test]
fn double_echo_fixed_and_bare_echo_blank_line() {
    // A fn whose last body statement is a bare command prints ONCE: the
    // trailing command is the block value, not also sunk.
    let (out, captured) = run_capturing("fn g(){ echo hi }\ng()");
    assert_eq!(out_of(&out.unwrap()), Value::Str("hi".into()));
    assert!(
        captured.is_empty(),
        "trailing command must not double-print: {captured:?}"
    );
    // Bare `echo` emits a blank line: its outcome stdout is "\n".
    let (_out, captured) = run_capturing("echo\n42");
    assert_eq!(captured.len(), 1);
    match &captured[0] {
        Value::Outcome(o) => assert_eq!(&*o.stdout, b"\n"),
        other => panic!("expected outcome, got {other:?}"),
    }
}

#[test]
fn top_level_ls_renders_as_table() {
    // An outcome with a structured `.out` renders as that structure (P1c).
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("only"), b"x").unwrap();
    let v = run_in("ls", dir.path()).unwrap();
    let rendered = crate::value::render::render_block(&v, 80);
    assert!(
        rendered.contains("name"),
        "ls should render a table: {rendered:?}"
    );
    assert!(
        rendered.contains("only"),
        "ls table should list the file: {rendered:?}"
    );
}

#[test]
fn defect3_forced_command_still_resolves_session_fn() {
    assert_eq!(
        run("fn greet(n:str){ (n) }\n^greet world").unwrap(),
        Value::Str("world".into())
    );
}

#[test]
fn defect4_stat_modified_is_datetime() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a"), b"x").unwrap();
    let v = run_in("stat a", dir.path()).unwrap();
    let Value::Record(r) = out_of(&v) else {
        panic!("stat should be a record")
    };
    assert!(
        matches!(r.get("modified"), Some(Value::DateTime(_))),
        "modified must be a DateTime, got {:?}",
        r.get("modified")
    );
}

#[test]
fn defect5_command_resolves_in_value_position() {
    // `let r = ls` invokes the builtin zero-arg in value position.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a"), b"x").unwrap();
    let v = run_in("let r = ls\nr", dir.path()).unwrap();
    // `ls` now yields an outcome; its `.out` is the table (P1a).
    assert!(matches!(out_of(&v), Value::Table(rows) if rows.len() == 1));
}

#[test]
fn defect5_env_field_read_via_command() {
    // `env.PATH` reads by invoking the `env` builtin then projecting.
    unsafe { std::env::set_var("SHOAL_TEST_VAR", "hello") };
    let v = run("env.SHOAL_TEST_VAR").unwrap();
    assert_eq!(v, Value::Str("hello".into()));
}

#[test]
fn defect8_redirect_applies_to_builtin() {
    let dir = tempfile::tempdir().unwrap();
    run_in("echo hi > b.txt", dir.path()).unwrap();
    let body = std::fs::read_to_string(dir.path().join("b.txt")).unwrap();
    assert_eq!(body, "hi\n");
}

#[test]
fn defect9_recursion_guard_returns_error() {
    let (at_limit, code, message) = std::thread::Builder::new()
        // Debug evaluator frames are materially larger on macOS than Linux.
        // Keep the test stack explicit and comfortably above both platforms'
        // depth-127 proof while the runtime guard—not native exhaustion—owns
        // the depth-128 result.
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            let at_limit =
                run("fn descend(n:int){ if n == 0 { 0 } else { descend(n - 1) } }\ndescend(127)");
            let beyond =
                run("fn descend(n:int){ if n == 0 { 0 } else { descend(n - 1) } }\ndescend(128)")
                    .expect_err("the 129th nested call must hit the typed guard");
            (at_limit, beyond.code, beyond.msg)
        })
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(at_limit.unwrap(), Value::Int(0));
    assert_eq!(code, "recursion_limit");
    assert_eq!(
        message,
        format!(
            "maximum call depth of {} exceeded",
            crate::eval::call::MAX_CALL_DEPTH
        )
    );
}

#[test]
fn mutual_recursion_guard_returns_error_on_explicit_stack() {
    let (code, message) = std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            let error = run("fn left(){ right() }\nfn right(){ left() }\nleft()")
                .expect_err("mutual recursion must hit the typed guard");
            (error.code, error.msg)
        })
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(code, "recursion_limit");
    assert_eq!(
        message,
        format!(
            "maximum call depth of {} exceeded",
            crate::eval::call::MAX_CALL_DEPTH
        )
    );
}

#[test]
fn defect10_cd_inside_fn_body_is_rejected() {
    let err = run("fn f(){ cd / }\nf()").unwrap_err();
    assert_eq!(err.code, "custom");
    assert!(err.msg.contains("with cwd:"), "{}", err.msg);
}

#[test]
fn defect11_env_assignment_writes_session_env() {
    use crate::ast::*;
    let s = Span::default();
    let target = Expr::Field {
        recv: Box::new(Expr::Var {
            name: "env".into(),
            span: s,
        }),
        name: "SHOAL_ASSIGNED".into(),
        optional: false,
        span: s,
    };
    let program = Program {
        stmts: vec![
            Stmt::Assign {
                target,
                op: AssignOp::Set,
                value: Expr::Str {
                    value: "bar".into(),
                    span: s,
                },
                span: s,
            },
            Stmt::Expr {
                expr: Expr::Field {
                    recv: Box::new(Expr::Var {
                        name: "env".into(),
                        span: s,
                    }),
                    name: "SHOAL_ASSIGNED".into(),
                    optional: false,
                    span: s,
                },
                span: s,
            },
        ],
    };
    let v = eval(&program, std::env::current_dir().unwrap()).unwrap();
    assert_eq!(v, Value::Str("bar".into()));
}

#[test]
fn defect11_env_assignment_rejected_in_fn_body() {
    use crate::ast::*;
    let s = Span::default();
    let assign = Stmt::Assign {
        target: Expr::Field {
            recv: Box::new(Expr::Var {
                name: "env".into(),
                span: s,
            }),
            name: "X".into(),
            optional: false,
            span: s,
        },
        op: AssignOp::Set,
        value: Expr::Str {
            value: "1".into(),
            span: s,
        },
        span: s,
    };
    // fn f() { env.X = "1" }  then  f()
    let decl = FnDecl {
        name: "f".into(),
        params: vec![],
        rest: None,
        ret: None,
        body: Block {
            stmts: vec![assign],
            span: s,
        },
        doc: None,
        exported: false,
        span: s,
    };
    let program = Program {
        stmts: vec![
            Stmt::Fn { decl },
            Stmt::Expr {
                expr: Expr::FnCall {
                    name: "f".into(),
                    args: Args::empty(),
                    span: s,
                },
                span: s,
            },
        ],
    };
    let err = eval(&program, std::env::current_dir().unwrap()).unwrap_err();
    assert!(err.msg.contains("with env:"), "{}", err.msg);
}

#[test]
fn defect12_builtin_word_coercion() {
    // `sleep 0ms` binds the word to a duration; `sleep 0` to seconds. The
    // builtin now yields an outcome whose `.out` is null (P1a).
    assert_eq!(out_of(&run("sleep 0ms").unwrap()), Value::Null);
    assert_eq!(out_of(&run("sleep 0").unwrap()), Value::Null);
}

#[test]
fn defect12_fn_param_word_coercion() {
    // A bare CMD word binds to a typed fn param.
    let v = run("fn add1(n: int) { n + 1 }\nadd1 41").unwrap();
    assert_eq!(v, Value::Int(42));
}

#[test]
fn defect12_help_synthesis_returns_null() {
    let (out, captured) = run_capturing("fn deploy(env: str) { (env) }\ndeploy --help");
    assert_eq!(out.unwrap(), Value::Null);
    assert!(
        matches!(captured.last(), Some(Value::Str(s)) if s.contains("deploy") && s.contains("env")),
        "{captured:?}"
    );
}

#[test]
fn defect14_task_methods_and_jobs() {
    assert_eq!(
        run("let t = spawn { 2 + 3 }\nt.await()").unwrap(),
        Value::Int(5)
    );
    let is_done = run("let t = spawn { 7 }\nt.await()\nt.is_done()").unwrap();
    assert_eq!(is_done, Value::Bool(true));
    // `jobs` returns the registry table.
    let jobs = run("spawn { 1 }\njobs").unwrap();
    assert!(matches!(jobs, Value::Table(rows) if !rows.is_empty()));
}

#[test]
fn jobs_snapshot_separates_active_work_from_completed_history() {
    let mut ev = Evaluator::new(std::env::current_dir().unwrap());
    // Nothing spawned yet: a sane, zero-I/O empty snapshot.
    let empty = ev.jobs_snapshot();
    assert_eq!(empty.total, 0);
    assert_eq!(empty.running, 0);
    assert_eq!(empty.suspended, 0);
    assert_eq!(empty.completed, 0);

    // Awaiting every spawned task deterministically drives them to done,
    // so the post-await snapshot is a stable total/zero-running count.
    let prog = crate::syntax::parse(
        "let a = spawn { 1 + 1 }\nlet b = spawn { 2 + 2 }\na.await()\nb.await()",
    )
    .unwrap();
    ev.eval_program(&prog).unwrap();
    let snap = ev.jobs_snapshot();
    assert_eq!(snap.total, 0, "completed tasks are not active prompt jobs");
    assert_eq!(snap.running, 0, "both were awaited to completion");
    assert_eq!(snap.completed, 2, "both remain in bounded job history");
}

#[test]
fn completed_job_history_is_bounded_without_invalidating_handles() {
    let ev = Evaluator::new(std::env::current_dir().unwrap());
    let mut handles = Vec::new();
    for index in 0..(crate::eval::exec_state::MAX_COMPLETED_JOBS + 17) {
        let task = crate::value::TaskVal::new(format!("completed-{index}"));
        task.finish(Ok(Value::Int(index as i64)));
        ev.exec.jobs.register(task.clone());
        handles.push(task);
    }

    let snapshot = ev.jobs_snapshot();
    assert_eq!(snapshot.total, 0);
    assert_eq!(
        snapshot.completed,
        crate::eval::exec_state::MAX_COMPLETED_JOBS
    );
    let Value::Table(rows) = ev.jobs_table() else {
        panic!("jobs must remain a table")
    };
    assert_eq!(rows.len(), crate::eval::exec_state::MAX_COMPLETED_JOBS);
    assert_eq!(
        handles[0].wait().unwrap(),
        Value::Int(0),
        "a handle remains valid after its registry row is pruned"
    );
}

#[test]
fn active_and_suspended_jobs_are_never_pruned() {
    let ev = Evaluator::new(std::env::current_dir().unwrap());
    let running = crate::value::TaskVal::new("running");
    let stopped = crate::value::TaskVal::new("stopped");
    stopped.mark_suspended();
    ev.exec.jobs.register(running);
    ev.exec.jobs.register(stopped);

    let snapshot = ev.jobs_snapshot();
    assert_eq!(snapshot.running, 1);
    assert_eq!(snapshot.suspended, 1);
    assert_eq!(snapshot.total, 2);
    assert_eq!(snapshot.completed, 0);
}

#[test]
fn echo_renders_non_scalar_values() {
    let v = run("let items = [1,2,3]\necho (items)").unwrap();
    assert_eq!(out_of(&v), Value::Str("[1, 2, 3]".into()));
}

#[test]
fn record_transcript_binds_it_and_out() {
    // `it`/`out` are REPL-only at parse time, so this transcript test
    // parses in REPL context.
    let repl = |src: &str| {
        crate::syntax::parse_with_ctx(
            src,
            crate::syntax::ParseCtx {
                repl: true,
                ..Default::default()
            },
        )
        .unwrap()
    };
    let mut ev = Evaluator::new(std::env::current_dir().unwrap());
    ev.record_transcript(&Value::Int(7)).unwrap();
    ev.record_transcript(&Value::Str("hi".into())).unwrap();
    let it = ev.eval_program(&repl("it")).unwrap();
    assert_eq!(it, Value::Str("hi".into()));
    let out = ev.eval_program(&repl("out")).unwrap();
    assert_eq!(
        out,
        Value::List(vec![Value::Int(7), Value::Str("hi".into())])
    );
}

#[test]
fn record_transcript_bounds_it_and_out_together() {
    let mut ev = Evaluator::new(std::env::current_dir().unwrap());
    for value in 0..=MAX_REPL_TRANSCRIPT_VALUES {
        ev.record_transcript(&Value::Int(value as i64)).unwrap();
    }
    assert_eq!(ev.it(), &Value::Int(MAX_REPL_TRANSCRIPT_VALUES as i64));
    let Some(Value::List(out)) = ev.env().get("out") else {
        panic!("out binding is not a list")
    };
    assert_eq!(out.len(), MAX_REPL_TRANSCRIPT_VALUES);
    assert_eq!(out.first(), Some(&Value::Int(1)));
    assert_eq!(
        out.last(),
        Some(&Value::Int(MAX_REPL_TRANSCRIPT_VALUES as i64))
    );
}

#[test]
fn record_transcript_failure_leaves_it_and_out_unchanged() {
    let mut ev = Evaluator::new(std::env::current_dir().unwrap());
    ev.record_transcript(&Value::Int(7)).unwrap();
    let retained = Value::List(vec![
        Value::Str("x".repeat(800));
        MAX_REPL_TRANSCRIPT_VALUES
    ]);
    ev.env()
        .declare("out", retained.clone(), true)
        .expect("the baseline transcript fits its per-binding wall");

    let error = ev
        .record_transcript(&Value::Str("y".repeat(1024 * 1024)))
        .expect_err("the expanded out list exceeds its per-binding wall");
    assert_eq!(error.code, "binding_value_limit");
    assert_eq!(ev.it(), &Value::Int(7));
    assert_eq!(ev.env().get("it"), Some(Value::Int(7)));
    assert_eq!(ev.env().get("out"), Some(retained));
}

#[test]
fn builtin_retry_and_parallel_and_save() {
    assert_eq!(run("retry(3, () => 42)").unwrap(), Value::Int(42));
    assert_eq!(
        run("parallel(() => 1, () => 2)").unwrap(),
        Value::List(vec![Value::Int(1), Value::Int(2)])
    );
    let dir = tempfile::tempdir().unwrap();
    run_in("save(\"out.txt\", \"payload\")", dir.path()).unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("out.txt")).unwrap(),
        "payload"
    );
}

#[test]
fn builtin_retry_eventually_surfaces_error() {
    let err = run("retry(2, () => missing_command_xyz)").unwrap_err();
    assert!(
        err.code == "undefined_var" || err.code == "not_found",
        "{}",
        err.code
    );
}

#[test]
fn arithmetic_and_binding() {
    assert_eq!(run("let x = 2 + 3\nx * 4").unwrap(), Value::Int(20));
}

#[test]
fn strict_conditions_and_short_circuit() {
    assert_eq!(
        run("false && missing\ntrue || missing").unwrap(),
        Value::Bool(true)
    );
    assert_eq!(run("if true { 7 } else { 9 }").unwrap(), Value::Int(7));
    assert_eq!(run("if [1] { 2 }").unwrap_err().code, "type_error");
}

#[test]
fn functions_are_callable() {
    assert_eq!(
        run("fn twice(x: int) { x * 2 }\ntwice(21)").unwrap(),
        Value::Int(42)
    );
}

#[test]
fn captured_external_outcome_is_structured() {
    let value = run("let r = sh { printf hello }\nr.out").unwrap();
    assert_eq!(value, Value::Str("hello".into()));
}

#[test]
fn failed_statement_preserves_process_diagnostics() {
    let err = run("sh { printf boom >&2; exit 7 }").unwrap_err();
    assert_eq!(err.code, "cmd_failed");
    assert_eq!(err.status, Some(7));
    assert_eq!(err.stderr.as_deref(), Some("boom"));
}

#[test]
fn failed_statement_routes_captured_stdout_before_raising() {
    let (result, captured) = run_capturing("/bin/sh -c 'printf stdout-before-failure; exit 7'");
    let error = result.expect_err("nonzero statement must still raise");
    assert_eq!(error.code, "cmd_failed");
    assert_eq!(error.status, Some(7));
    assert_eq!(captured.len(), 1);
    let Value::Outcome(outcome) = &captured[0] else {
        panic!(
            "failed external must route its outcome, got {:?}",
            captured[0]
        );
    };
    assert!(!outcome.ok);
    assert_eq!(outcome.stdout.as_slice(), b"stdout-before-failure");
}

#[test]
fn typed_builtins_dispatch_before_path() {
    let dir = tempfile::tempdir().unwrap();
    let program = crate::syntax::parse("touch a\nls").unwrap();
    let value = out_of(&eval(&program, dir.path()).unwrap());
    assert!(
        matches!(value, Value::Table(rows) if rows.len() == 1 && rows[0]["name"] == Value::Path("a".into()))
    );

    let rm = crate::syntax::parse("rm a").unwrap();
    let value = out_of(&eval(&rm, dir.path()).unwrap());
    assert!(
        matches!(value, Value::List(rows) if matches!(&rows[0], Value::Record(r) if matches!(r.get("trash"), Some(Value::Path(_)))))
    );
    assert!(!dir.path().join("a").exists());
}

fn adapter_eval(toml: &str, src: &str) -> VResult<Value> {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("fixture.toml"), toml).unwrap();
    let (catalog, warnings) = AdapterCatalog::load_dir(dir.path());
    assert!(warnings.is_empty(), "{warnings:?}");
    let mut evaluator = Evaluator::new(dir.path().into());
    evaluator.set_adapters(catalog);
    evaluator.eval_program(&crate::syntax::parse(src).unwrap())
}

#[test]
fn adapters_rewrite_parse_and_honor_ok_codes() {
    let lines = adapter_eval(
        r#"[cmd.fixture]
bin="/usr/bin/printf"
invoke=["one\ntwo\n"]
output={parse="lines",type="list<str>"}
"#,
        "fixture",
    )
    .unwrap();
    assert!(
        matches!(lines, Value::Outcome(o) if o.out_value() == Value::List(vec![Value::Str("one".into()), Value::Str("two".into())]))
    );

    let accepted = adapter_eval(
        r#"[cmd.accept]
bin="/bin/sh"
ok_codes=[0,1]
invoke=["-c","exit 1"]
"#,
        "accept",
    )
    .unwrap();
    assert!(matches!(accepted, Value::Outcome(o) if o.ok && o.status == Some(1)));
}

#[test]
fn adapter_typed_flags_fail_before_spawn() {
    let error = adapter_eval(
        r#"[cmd.typed]
bin="/usr/bin/printf"
params={jobs="int"}
"#,
        "typed --jobs=nope",
    )
    .unwrap_err();
    assert_eq!(error.code, "arg_error");
    assert!(error.msg.contains("expected int"));
}

#[test]
fn adapter_consumed_flag_never_reaches_argv() {
    // Regression for the git-status porcelain corruption (shoal-adapters'
    // `consumed` rule, defect fix): `--short`/`-s` must stay a
    // recognized, validated flag but never be appended to argv, since
    // git's `--porcelain=v2` parser assumes an exact byte layout and
    // `--short` (last-wins) silently switches git to a different,
    // incompatible output format.
    let toml = r#"[cmd.fixture]
bin="/bin/echo"

[cmd.fixture.sub.status]
params = { short = "bool", branch = "bool" }
flags = { short = { s = "short", b = "branch" } }
invoke = ["status", "--porcelain=v2"]
consumed = ["short", "branch"]
"#;

    let long = adapter_eval(toml, "fixture status --short").unwrap();
    let Value::Outcome(o) = long else {
        panic!("expected outcome, got {long:?}")
    };
    assert_eq!(
        String::from_utf8(o.stdout.to_vec()).unwrap().trim(),
        "status --porcelain=v2",
        "--short must be accepted but dropped from argv"
    );

    let short = adapter_eval(toml, "fixture status -s").unwrap();
    let Value::Outcome(o) = short else {
        panic!("expected outcome, got {short:?}")
    };
    assert_eq!(
        String::from_utf8(o.stdout.to_vec()).unwrap().trim(),
        "status --porcelain=v2",
        "-s must be accepted but dropped from argv"
    );
}

#[test]
fn forced_head_bypasses_adapter() {
    // `^name` reaches the real command (language card): a forced head
    // must skip the adapter's flag/signature gate entirely. The corpus
    // runner carries no adapters, so this lives here.
    let toml = r#"[cmd.zzzfixture]
bin="zzzfixture-no-such-binary"

[cmd.zzzfixture.sub.log]
params = { follow = "bool" }
"#;
    // Unforced: the adapter gate rejects the unknown flag before spawn.
    let err = adapter_eval(toml, "zzzfixture log --oneline").unwrap_err();
    assert_eq!(err.code, "arg_error");
    assert!(err.msg.contains("unknown flag --oneline"));
    // Forced: dispatch bypasses the adapter and reaches PATH resolution
    // (`not_found` here — the bin doesn't exist — proving the adapter's
    // arg_error gate never ran).
    let err = adapter_eval(toml, "^zzzfixture log --oneline").unwrap_err();
    assert_eq!(err.code, "not_found");
}

#[test]
fn single_char_adapter_param_emits_posix_single_dash() {
    // A single-character param (git log's `n`) must reach the child as
    // `-n`, not `--n` — the adapter used to validate `--n` and then
    // forward it verbatim, which the real tool rejects, leaving the
    // adapter's own advertised flag unusable. printf echoes its argv
    // back so the emitted spelling is directly observable.
    let toml = r#"[cmd.fixture]
bin="/usr/bin/printf"
invoke=["%s %s"]
params={ n = "int?" }
output={parse="lines",type="list<str>"}
"#;
    for src in ["fixture --n=2", "fixture --n 2"] {
        let out = adapter_eval(toml, src).unwrap();
        let Value::Outcome(o) = out else {
            panic!("expected outcome");
        };
        assert_eq!(
            o.out_value(),
            Value::List(vec![Value::Str("-n 2".into())]),
            "{src} argv spelling"
        );
    }
}

#[test]
fn planning_derives_exact_builtin_paths_without_mutation() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a"), b"a").unwrap();
    let mut evaluator = Evaluator::new(dir.path().into());
    let program = crate::syntax::parse("cp a b\nrm a").unwrap();
    let plan = evaluator.plan_program(&program).unwrap();
    assert!(plan.effects.contains(&Effect::FsRead {
        paths: vec![dir.path().join("a")]
    }));
    assert!(plan.effects.contains(&Effect::FsWrite {
        paths: vec![dir.path().join("b")]
    }));
    assert!(plan.effects.contains(&Effect::FsDelete {
        paths: vec![dir.path().join("a")]
    }));
    assert!(dir.path().join("a").exists());
    assert!(!dir.path().join("b").exists());
}

#[test]
fn planning_substitutes_adapter_effects() {
    let dir = tempfile::tempdir().unwrap();
    let mut evaluator = Evaluator::new(dir.path().into());
    assert!(evaluator.load_bundled_adapters().is_empty());
    let plan = evaluator
        .plan_program(&crate::syntax::parse("git push origin main").unwrap())
        .unwrap();
    assert!(plan.effects.contains(&Effect::FsRead {
        paths: vec![dir.path().into()]
    }));
    assert!(plan.effects.contains(&Effect::NetConnect {
        host: "origin".into(),
        port: 443
    }));
    assert!(
        plan.effects
            .iter()
            .any(|e| matches!(e, Effect::ProcSpawn { argv0, .. } if argv0 == "git"))
    );
}

#[test]
fn planning_unknown_and_sh_are_opaque_and_spawn_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("marker");
    let src = format!("unknown-command\nsh {{ touch {} }}", marker.display());
    let mut evaluator = Evaluator::new(dir.path().into());
    let plan = evaluator
        .plan_program(&crate::syntax::parse(&src).unwrap())
        .unwrap();
    assert!(plan.effects.contains(&Effect::Opaque));
    assert!(!marker.exists());
}

// ---- site/content/internals/language-conformance-contract.md binary-content-hash spawn pinning ------------------------

/// `hash_resolved_bin` must produce reef/leash's exact blake3-hex so a pin
/// an author copies from `reef`/`which` output compares equal to what the
/// spawn gate computes. Cross-check against all three producers.
#[test]
fn hash_resolved_bin_matches_reef_and_leash_encoding() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("toolbin");
    std::fs::write(&bin, b"#!/bin/sh\necho hi\n").unwrap();
    let ev = Evaluator::new(dir.path().into());
    let got = ev
        .hash_resolved_bin(OsStr::new(bin.as_os_str()))
        .expect("absolute path is hashable");
    assert!(!got.is_empty());
    // Same as hashing the bytes directly (reef's `hash_bytes`)…
    assert_eq!(
        got,
        crate::reef::hashcache::hash_bytes(b"#!/bin/sh\necho hi\n")
    );
    // …and as reef's file-hash cache…
    assert_eq!(
        got,
        crate::reef::hashcache::HashCache::new()
            .hash_file(&bin)
            .unwrap()
    );
    // …and as leash's own preflight hasher (the exec-time verifier).
    assert_eq!(got, crate::leash::preflight_spawn(&bin, &[]).unwrap().hash);
}

#[test]
fn hash_resolved_bin_streams_multi_chunk_files_and_rejects_directories() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("large-toolbin");
    let bytes = vec![b'z'; 3 * 64 * 1024 + 19];
    std::fs::write(&bin, &bytes).unwrap();
    let evaluator = Evaluator::new(dir.path().into());
    assert_eq!(
        evaluator
            .hash_resolved_bin(OsStr::new(bin.as_os_str()))
            .unwrap(),
        blake3::hash(&bytes).to_hex().to_string()
    );
    assert!(
        evaluator
            .hash_resolved_bin(OsStr::new(dir.path().as_os_str()))
            .is_none()
    );
}

#[test]
fn production_spawn_gate_hashing_does_not_use_whole_file_fs_read() {
    let source = include_str!("command/external.rs");
    let production = source.split("#[cfg(test)]").next().unwrap();
    assert!(!production.contains("self.host.fs.read(&resolved)"));
    assert!(production.contains("[0u8; 64 * 1024]"));
}

/// The security-critical gate, exercised directly (a full external spawn is
/// awkward in-harness): no policy and no-`proc_spawn` policy both allow every
/// spawn (the no-regression guarantee); a pinned allowlist admits only the
/// matching binary and denies an unlisted one.
#[test]
fn spawn_gate_no_regression_then_enforces_when_pinned() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("toolbin");
    std::fs::write(&bin, b"real binary bytes").unwrap();
    let bin_os = OsStr::new(bin.as_os_str());
    let hash = crate::reef::hashcache::hash_bytes(b"real binary bytes");

    // 1. No leash policy installed at all ⇒ allow (today's behavior).
    let ev = Evaluator::new(dir.path().into());
    assert!(ev.spawn_gate(bin_os, None, Span::default()).is_ok());

    // 2. Permissive policy (no `proc_spawn` grants) ⇒ allow. This is the
    //    default a human principal gets; a regression here would break the
    //    shell for everyone.
    let mut ev = Evaluator::new(dir.path().into());
    ev.set_leash_policy(LeashPolicy::permissive("human"), "human");
    assert!(ev.spawn_gate(bin_os, None, Span::default()).is_ok());

    // 3. Scoped fs policy but still no `proc_spawn` grants ⇒ allow.
    let mut ev = Evaluator::new(dir.path().into());
    ev.set_leash_policy(
        LeashPolicy::from_toml("[principal.agent]\n\n[principal.agent.fs]\nread=[\"/work/**\"]\n")
            .unwrap(),
        "agent",
    );
    assert!(ev.spawn_gate(bin_os, None, Span::default()).is_ok());

    // 4. Pinned to this binary's exact hash ⇒ allow it (hashed here, since
    //    reef didn't resolve it — reef_hash is None).
    let mut ev = Evaluator::new(dir.path().into());
    ev.set_leash_policy(
        LeashPolicy::from_toml(&format!("[principal.agent]\nproc_spawn = [\"{hash}\"]\n")).unwrap(),
        "agent",
    );
    assert!(ev.spawn_gate(bin_os, None, Span::default()).is_ok());

    // 5. Pinned to a DIFFERENT hash (and the name is not listed) ⇒ deny.
    let mut ev = Evaluator::new(dir.path().into());
    ev.set_leash_policy(
        LeashPolicy::from_toml(&format!(
            "[principal.agent]\nproc_spawn = [\"{}\"]\n",
            "00".repeat(32)
        ))
        .unwrap(),
        "agent",
    );
    let err = ev
        .spawn_gate(bin_os, None, Span::default())
        .expect_err("unlisted binary must be denied under an active pin");
    assert_eq!(err.code, "spawn_denied");

    // 6. Reusing reef's already-computed hash takes the same allow path
    //    without touching the file (pass a bogus path but the real hash).
    let mut ev = Evaluator::new(dir.path().into());
    ev.set_leash_policy(
        LeashPolicy::from_toml(&format!("[principal.agent]\nproc_spawn = [\"{hash}\"]\n")).unwrap(),
        "agent",
    );
    assert!(
        ev.spawn_gate(
            OsStr::new("/nonexistent/tool"),
            Some(&hash),
            Span::default()
        )
        .is_ok()
    );
}

/// `plan_derive` now emits a real, non-empty `bin_hash` for an adapter whose
/// bin resolves to a real file — the content hash a `proc_spawn` pin checks.
#[test]
fn planning_emits_real_bin_hash_for_resolved_adapter() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("toolbin");
    let body = b"fixture tool bytes for planning";
    std::fs::write(&bin, body).unwrap();
    // An adapter whose `bin` is the absolute fixture path (host-independent).
    std::fs::write(
        dir.path().join("mytool.toml"),
        format!("[cmd.mytool]\nbin=\"{}\"\n", bin.display()),
    )
    .unwrap();
    let (catalog, warnings) = AdapterCatalog::load_dir(dir.path());
    assert!(warnings.is_empty(), "{warnings:?}");
    let mut evaluator = Evaluator::new(dir.path().into());
    evaluator.set_adapters(catalog);
    let plan = evaluator
        .plan_program(&crate::syntax::parse("mytool").unwrap())
        .unwrap();
    let spawn = plan
        .effects
        .iter()
        .find_map(|e| match e {
            Effect::ProcSpawn { bin_hash, .. } => Some(bin_hash.clone()),
            _ => None,
        })
        .expect("adapter spawn effect present");
    assert!(!spawn.is_empty(), "bin_hash must no longer be empty");
    assert_eq!(spawn, crate::reef::hashcache::hash_bytes(body));
}

#[test]
fn planning_unions_conditional_and_static_function_effects() {
    let dir = tempfile::tempdir().unwrap();
    let src = "fn cleanup() { rm old }\nif true { cleanup() } else { touch new }";
    let mut evaluator = Evaluator::new(dir.path().into());
    let parsed = crate::syntax::parse(src).unwrap();
    let plan = evaluator.plan_program(&parsed).unwrap();
    assert!(plan.effects.contains(&Effect::FsDelete {
        paths: vec![dir.path().join("old")]
    }));
    assert!(plan.effects.contains(&Effect::FsWrite {
        paths: vec![dir.path().join("new")]
    }));
}

// --- match: type / record / list patterns (site/content/internals/language-conformance-contract.md) -----------------

#[test]
fn match_type_pattern_binds_and_falls_through() {
    assert_eq!(
        run(r#"match 5 { int n => "int:{n}"; _ => "other" }"#).unwrap(),
        Value::Str("int:5".into())
    );
    assert_eq!(
        run(r#"match "hi" { str s => "str:{s}"; _ => "other" }"#).unwrap(),
        Value::Str("str:hi".into())
    );
    // A type mismatch falls through to the next arm.
    assert_eq!(
        run(r#"match "hi" { int n => "int:{n}"; str s => "str:{s}" }"#).unwrap(),
        Value::Str("str:hi".into())
    );
    // A bare type name with no binder is a plain bind (matches anything).
    assert_eq!(
        run(r#"match 5 { int => 1; _ => 0 }"#).unwrap(),
        Value::Int(1)
    );
}

#[test]
fn match_record_pattern_shorthand_sub_and_open() {
    assert_eq!(
        run(r#"match {name: "ada", age: 30} { {name, age} => "{name} is {age}"; _ => "no" }"#)
            .unwrap(),
        Value::Str("ada is 30".into())
    );
    // Nested record sub-pattern.
    assert_eq!(
        run("match {point: {x: 1, y: 2}} { {point: {x, y}} => x + y; _ => 0 }").unwrap(),
        Value::Int(3)
    );
    // Missing field falls through (open matching only ignores *extra*).
    assert_eq!(
        run(r#"match {name: "ada"} { {name, age} => "has age"; _ => "no age" }"#).unwrap(),
        Value::Str("no age".into())
    );
    // Record + nested list sub-pattern.
    assert_eq!(
        run("match {items: [1, 2, 3]} { {items: [a, b, c]} => a + b + c; _ => 0 }").unwrap(),
        Value::Int(6)
    );
}

#[test]
fn match_record_pattern_guard_composes() {
    assert_eq!(
            run(r#"match {status: 200} { {status} if status >= 200 && status < 300 => "ok"; {status} => "other:{status}" }"#)
                .unwrap(),
            Value::Str("ok".into())
        );
    assert_eq!(
            run(r#"match {status: 404} { {status} if status >= 200 && status < 300 => "ok"; {status} => "other:{status}" }"#)
                .unwrap(),
            Value::Str("other:404".into())
        );
}

#[test]
fn match_list_pattern_arity_rest_and_empty() {
    assert_eq!(
        run("match [1, 2, 3] { [a, b, c] => a + b + c; _ => 0 }").unwrap(),
        Value::Int(6)
    );
    // `...rest` binds the tail as a list.
    assert_eq!(
        run("match [1, 2, 3, 4] { [first, ...rest] => rest.len(); _ => 0 }").unwrap(),
        Value::Int(3)
    );
    // Fixed arity: a length mismatch falls through.
    assert_eq!(
        run(r#"match [1, 2] { [a, b, c] => "three"; [a, b] => "two"; _ => "other" }"#).unwrap(),
        Value::Str("two".into())
    );
    assert_eq!(
        run(r#"match [] { [] => "empty"; _ => "nonempty" }"#).unwrap(),
        Value::Str("empty".into())
    );
    assert_eq!(
        run(r#"match [1] { [] => "empty"; [a] => "one:{a}"; _ => "other" }"#).unwrap(),
        Value::Str("one:1".into())
    );
}

#[test]
fn match_comma_separated_arms_parse() {
    assert_eq!(
        run(r#"match 2 { 1 => "a", 2 => "b", _ => "c" }"#).unwrap(),
        Value::Str("b".into())
    );
}

// --- data namespaces ------------------------------------------------------

#[test]
fn json_namespace_roundtrips() {
    assert_eq!(run(r#"json.parse('{"a":1}').a"#).unwrap(), Value::Int(1));
    assert_eq!(
        run("json.stringify([1, 2, 3])").unwrap(),
        Value::Str("[1,2,3]".into())
    );
    // A bound name shadows the namespace.
    assert_eq!(run("let json = 7\njson").unwrap(), Value::Int(7));
    // Invalid JSON is an arg_error.
    assert_eq!(
        run(r#"json.parse('{not json}')"#).unwrap_err().code,
        "arg_error"
    );
}

#[test]
fn json_number_range_errors_leave_the_evaluator_usable() {
    let mut evaluator = Evaluator::new(std::env::current_dir().unwrap());
    let program = crate::syntax::parse("json.parse('9223372036854775808')").unwrap();
    let error = evaluator.eval_program(&program).unwrap_err();
    assert_eq!(error.code, "number_range");
    assert!(error.msg.contains("9223372036854775808"));
    assert!(
        error
            .hint
            .as_deref()
            .is_some_and(|hint| hint.contains("strings"))
    );

    assert_eq!(
        evaluator
            .eval_program(&crate::syntax::parse("json.parse('9007199254740992')").unwrap())
            .unwrap(),
        Value::Int(9_007_199_254_740_992)
    );
    assert_eq!(
        evaluator
            .eval_program(&crate::syntax::parse("40 + 2").unwrap())
            .unwrap(),
        Value::Int(42)
    );
}

#[test]
fn yaml_and_toml_and_csv_namespaces() {
    // yaml round-trips a scalar map.
    assert_eq!(run("yaml.parse('a: 1').a").unwrap(), Value::Int(1));
    // toml parses a key.
    assert_eq!(run("toml.parse('a = 1').a").unwrap(), Value::Int(1));
    // csv parses a header row into a table of records.
    let v = run(r#"csv.parse("name,age\nada,30")"#).unwrap();
    let Value::Table(rows) = v else {
        panic!("csv.parse should be a table, got {v:?}")
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], Value::Str("ada".into()));
    assert_eq!(rows[0]["age"], Value::Str("30".into()));
}

#[test]
fn oversized_structured_data_is_typed_and_the_evaluator_recovers() {
    let document = format!(
        "[{}]",
        std::iter::repeat_n("null", crate::eval::data_codecs::MAX_DATA_NODES)
            .collect::<Vec<_>>()
            .join(",")
    );
    let source = format!("json.parse('{document}')");
    let program = crate::syntax::parse(&source).unwrap();
    let mut evaluator = Evaluator::new(std::env::current_dir().unwrap());
    let error = evaluator.eval_program(&program).unwrap_err();
    assert_eq!(error.code, "data_materialization_limit");
    assert!(error.msg.contains("nodes"));
    assert!(
        error
            .hint
            .as_deref()
            .is_some_and(|hint| hint.contains("stream"))
    );

    assert_eq!(
        evaluator
            .eval_program(&crate::syntax::parse("40 + 2").unwrap())
            .unwrap(),
        Value::Int(42),
        "rejecting oversized structured data must leave the evaluator usable"
    );
}

#[test]
fn math_namespace_constants_and_fns() {
    assert_eq!(run("math.sqrt(4)").unwrap(), Value::Float(2.0));
    let Value::Float(pi) = run("math.pi").unwrap() else {
        panic!("math.pi should be a float")
    };
    assert!((pi - std::f64::consts::PI).abs() < 1e-12);
    assert_eq!(run("math.max(3, 7)").unwrap(), Value::Float(7.0));
    assert_eq!(run("math.clamp(9, 0, 5)").unwrap(), Value::Float(5.0));
    // clamp with lo > hi is an arg_error.
    assert_eq!(run("math.clamp(1, 5, 0)").unwrap_err().code, "arg_error");
}

#[test]
fn os_namespace_reports_platform() {
    assert_eq!(
        run("os.platform()").unwrap(),
        Value::Str(std::env::consts::OS.into())
    );
    assert_eq!(
        run("os.arch()").unwrap(),
        Value::Str(std::env::consts::ARCH.into())
    );
    assert_eq!(
        run("os.pid()").unwrap(),
        Value::Int(std::process::id() as i64)
    );
    assert!(matches!(run("os.cpus()").unwrap(), Value::Int(n) if n >= 1));
    assert!(matches!(run("os.env()").unwrap(), Value::Record(_)));
}

#[test]
#[ignore = "requires network access; gated out of CI"]
fn http_get_is_typed() {
    let v = run(r#"http.get("https://example.com")"#).unwrap();
    let Value::Record(r) = v else { panic!() };
    assert!(matches!(r.get("status"), Some(Value::Int(_))));
    assert!(matches!(r.get("ok"), Some(Value::Bool(_))));
    assert!(matches!(r.get("body"), Some(Value::Str(_))));
}

#[test]
fn http_redirects_never_connect_to_an_unplanned_second_authority() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    let denied = TcpListener::bind("127.0.0.1:0").unwrap();
    denied.set_nonblocking(true).unwrap();
    let denied_address = denied.local_addr().unwrap();

    let redirect = TcpListener::bind("127.0.0.1:0").unwrap();
    let redirect_address = redirect.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = redirect.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut request = [0u8; 1024];
        let read = stream.read(&mut request).unwrap();
        assert!(request[..read].starts_with(b"GET /start HTTP/1.1"));
        write!(
            stream,
            "HTTP/1.1 302 Found\r\nLocation: http://{denied_address}/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        stream.flush().unwrap();
    });

    let response = run(&format!("http.get(\"http://{redirect_address}/start\")")).unwrap();
    server.join().unwrap();
    let Value::Record(response) = response else {
        panic!("HTTP response must remain typed")
    };
    assert_eq!(response["status"], Value::Int(302));
    assert_eq!(response["ok"], Value::Bool(false));
    assert!(
        matches!(denied.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "the redirect target received a connection absent from the effect plan"
    );

    let agent = crate::eval::namespaces::http_agent();
    assert_eq!(agent.config().max_redirects(), 0);
    assert!(
        agent.config().proxy().is_none(),
        "ambient process proxy authority must not bypass the request plan"
    );
}

// --- structured builtins head / ln ----------------------------------------

#[test]
fn head_returns_first_lines() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f"), b"a\nb\nc\nd\n").unwrap();
    assert_eq!(
        out_of(&run_in("head f 2", dir.path()).unwrap()),
        Value::List(vec![Value::Str("a".into()), Value::Str("b".into())])
    );
    // Default n = 10 returns all four.
    assert!(
        matches!(out_of(&run_in("head f", dir.path()).unwrap()), Value::List(xs) if xs.len() == 4)
    );
}

#[test]
fn ln_creates_symlink_and_hardlink() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("orig"), b"data").unwrap();
    run_in("ln --symbolic orig slink", dir.path()).unwrap();
    assert!(
        dir.path()
            .join("slink")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink()
    );
    run_in("ln orig hard", dir.path()).unwrap();
    assert_eq!(
        std::fs::read(dir.path().join("hard")).unwrap(),
        b"data".to_vec()
    );
}

// --- modules --------------------------------------------------------------

#[test]
fn use_binds_module_exports_and_runs_fns() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("greet.shl"),
        "export fn hello(who: str) { \"hi {who}\" }\nexport let version = 3\nfn private() { 1 }",
    )
    .unwrap();
    // A module fn runs as a namespaced command.
    assert_eq!(
        run_in("use ./greet\ngreet.hello(\"ada\")", dir.path()).unwrap(),
        Value::Str("hi ada".into())
    );
    // A value export is a field.
    assert_eq!(
        run_in("use ./greet\ngreet.version", dir.path()).unwrap(),
        Value::Int(3)
    );
    // A non-exported decl is not visible.
    assert_eq!(
        run_in("use ./greet\ngreet.private", dir.path())
            .unwrap_err()
            .code,
        "field_missing"
    );
}

#[test]
fn circular_use_errors() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.shl"), "use ./b\nexport let x = 1").unwrap();
    std::fs::write(dir.path().join("b.shl"), "use ./a\nexport let y = 2").unwrap();
    let err = run_in("use ./a", dir.path()).unwrap_err();
    assert_eq!(err.code, "custom");
    assert!(err.msg.contains("circular"), "{}", err.msg);
}

#[test]
fn missing_module_errors() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        run_in("use ./nope", dir.path()).unwrap_err().code,
        "not_found"
    );
}

// --- plan / apply / explain -----------------------------------------------

#[test]
fn plan_renders_effects_without_running() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("x"), b"x").unwrap();
    let v = run_in("plan { rm x }", dir.path()).unwrap();
    let Value::Record(r) = &v else {
        panic!("plan should be a record, got {v:?}")
    };
    // The file is untouched — plan spawns/mutates nothing.
    assert!(dir.path().join("x").exists());
    let Some(Value::List(effects)) = r.get("effects") else {
        panic!("plan record needs effects")
    };
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Value::Str(s) if s.starts_with("delete"))),
        "{effects:?}"
    );
    assert!(matches!(r.get("id"), Some(Value::Int(_))));
}

#[test]
fn apply_runs_a_derived_plan() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("x"), b"x").unwrap();
    // `plan { … }` derives (id 1) without mutating; `apply 1` runs it.
    let out = run_in("plan { rm x }\napply 1", dir.path()).unwrap();
    // Now the rm actually ran.
    assert!(!dir.path().join("x").exists());
    assert!(matches!(out_of(&out), Value::List(_)));
}

#[test]
fn explain_reports_effects_of_source() {
    let dir = tempfile::tempdir().unwrap();
    let v = run_in(r#"explain("rm x")"#, dir.path()).unwrap();
    let Value::Record(r) = v else { panic!() };
    assert_eq!(r.get("source"), Some(&Value::Str("rm x".into())));
    assert!(matches!(r.get("effects"), Some(Value::List(_))));
}

// --- task suspend / resume ------------------------------------------------

#[test]
fn task_suspend_resume_methods_and_entrypoints() {
    // Value-method surface: `.suspend()`/`.resume()`/`.is_suspended()`.
    let v = run("let t = spawn { sleep 0ms\n1 }\nt.suspend()\nt.is_suspended()").unwrap();
    assert_eq!(v, Value::Bool(true));
    let v =
        run("let t = spawn { sleep 0ms\n1 }\nt.suspend()\nt.resume()\nt.is_suspended()").unwrap();
    assert_eq!(v, Value::Bool(false));

    // Kernel-callable entry points + jobs snapshot accounting.
    let mut ev = Evaluator::new(std::env::current_dir().unwrap());
    let prog = crate::syntax::parse("spawn { sleep 5s }").unwrap();
    let task = ev.eval_program(&prog).unwrap();
    let Value::Task(t) = task else { panic!() };
    assert!(ev.suspend_task(t.id));
    assert!(t.is_suspended());
    assert_eq!(ev.jobs_snapshot().suspended, 1);
    assert!(ev.resume_task(t.id));
    assert!(!t.is_suspended());
    assert!(!ev.suspend_task(999_999));
    // fg lookup resolves a live task.
    assert!(ev.task_by_id(t.id).is_some());
    t.cancel();
}

/// A foreground external command stopped by Ctrl-Z (site/content/internals/language-conformance-contract.md) is recorded
/// as a `stopped` job that lists alongside spawned tasks, resolves to its
/// pid for `fg`/`bg`, and walks running↔stopped→done as the REPL drives it —
/// all without a real process (this test only exercises the jobs-table
/// bookkeeping, never a SIGTSTP/SIGCONT hook). The underlying OS mechanics
/// this bookkeeping represents — `WUNTRACED`/`WIFSTOPPED` mapping to a
/// stopped `ExecResult`, `SIGCONT` resuming a real stopped child to
/// completion, the `PARKED_JOBS` registry (`take_stopped_job` exactly once,
/// `shutdown_stopped_jobs` draining without a leak), and the `reaped` guard
/// against re-signalling an already-reaped/pid-recycled job — are covered
/// against the OS with real child processes in
/// `crates/shoal-exec/src/pty.rs`'s own `#[cfg(test)] mod tests`. What
/// remains untested anywhere (needs a real controlling terminal, so it's a
/// manual-verification gap, not an automatable one) is the live end-to-end
/// round trip: a user's actual Ctrl-Z keystroke being turned into `SIGTSTP`
/// by the pty line discipline, through the REPL prompt, to `fg`/`bg`.
#[test]
fn stopped_external_command_lists_and_transitions_in_the_jobs_table() {
    fn job_state(ev: &Evaluator, id: u64) -> Option<String> {
        let Value::Table(rows) = ev.jobs_table() else {
            return None;
        };
        rows.iter()
            .find(|r| matches!(r.get("id"), Some(Value::Int(n)) if *n as u64 == id))
            .and_then(|r| match r.get("state") {
                Some(Value::Str(s)) => Some(s.clone()),
                _ => None,
            })
    }

    let mut ev = Evaluator::new(std::env::current_dir().unwrap());
    let id = ev.register_stopped_external(4242, 4242, "sleep 30".into());

    // The pending-stop notice is queued for the REPL exactly once.
    assert_eq!(ev.take_pending_stop(), Some((id, "sleep 30".to_string())));
    assert_eq!(ev.take_pending_stop(), None);

    // It resolves to its pid (for `fg`/`bg`) and shows as `stopped`.
    assert_eq!(ev.external_job_pid(id), Some(4242));
    assert_eq!(ev.last_external_job(), Some(id));
    assert_eq!(job_state(&ev, id).as_deref(), Some("stopped"));
    assert_eq!(ev.jobs_snapshot().suspended, 1);

    // Resuming (`fg`/`bg`) flips it back to running without signalling.
    assert!(ev.mark_external_resumed(id));
    assert_eq!(job_state(&ev, id).as_deref(), Some("running"));
    assert_eq!(ev.jobs_snapshot().running, 1);

    // A re-stop (`fg`'d then Ctrl-Z'd again) re-arms the notice + state.
    ev.mark_external_stopped(id);
    assert_eq!(job_state(&ev, id).as_deref(), Some("stopped"));
    assert_eq!(ev.take_pending_stop(), Some((id, "sleep 30".to_string())));

    // Finishing retires it: `done`, and no longer resolvable for `fg`/`bg`.
    assert!(ev.finish_external_job(id));
    assert_eq!(job_state(&ev, id).as_deref(), Some("done"));
    assert_eq!(ev.external_job_pid(id), None);
    assert_eq!(ev.last_external_job(), None);
    assert!(!ev.mark_external_resumed(999_999), "unknown id is a no-op");
}

#[test]
fn now_and_today_are_live_datetime_anchors() {
    // `now`/`today` (site/content/internals/language-conformance-contract.md) resolve to a datetime, not an undefined var.
    let this_year = jiff::Zoned::now().year() as i64;
    assert_eq!(run("now.year").unwrap(), Value::Int(this_year));
    assert_eq!(run("today.year").unwrap(), Value::Int(this_year));
    assert_eq!(run("now().year").unwrap(), Value::Int(this_year));
    // `today` is midnight: hour/minute/second all zero.
    assert_eq!(run("today.hour").unwrap(), Value::Int(0));
    assert_eq!(run("today.minute").unwrap(), Value::Int(0));
    // A user binding still shadows the anchor name.
    assert_eq!(run("let now = 5\nnow").unwrap(), Value::Int(5));
}

#[test]
fn duration_ago_and_from_now_compose_to_datetime() {
    // `.ago` is in the past, `.from_now` in the future (site/content/internals/language-conformance-contract.md).
    assert!(matches!(run("1h.ago").unwrap(), Value::DateTime(_)));
    assert!(matches!(run("30d.from_now").unwrap(), Value::DateTime(_)));
    // from_now is strictly after ago for the same duration.
    assert_eq!(run("1h.from_now > 1h.ago").unwrap(), Value::Bool(true));
    // Round-trips through datetime arithmetic: now + 1h ~ 1h.from_now.
    assert_eq!(run("1h.from_now > now").unwrap(), Value::Bool(true));
    assert_eq!(run("1h.ago < now").unwrap(), Value::Bool(true));
    // An unknown duration field is still a plain field_missing.
    assert_eq!(run("1h.nope").unwrap_err().code, "field_missing");
}

#[test]
fn assert_builtin_raises_assert_failed() {
    // False condition → assert_failed (site/content/internals/intercrate-protocol-contracts.md).
    let e = run("assert(1 == 2)").unwrap_err();
    assert_eq!(e.code, "assert_failed");
    // Custom message is carried through.
    let e = run(r#"assert(false, "boom")"#).unwrap_err();
    assert_eq!(e.code, "assert_failed");
    assert_eq!(e.msg, "boom");
    // True condition → null, no raise.
    assert_eq!(run("assert(1 == 1)").unwrap(), Value::Null);
    // Command-head spelling works too.
    assert_eq!(run("assert (2 > 1)").unwrap(), Value::Null);
    // Non-bool condition is a type_error, not a silent pass.
    assert_eq!(run("assert(3)").unwrap_err().code, "type_error");
}

#[test]
fn list_path_param_receives_all_glob_matches() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "").unwrap();
    std::fs::write(dir.path().join("b.txt"), "").unwrap();
    // A non-variadic `list<path>` param gets every sorted match (site/content/internals/language-conformance-contract.md).
    let v = run_in(
        "fn showpaths(paths: list<path>) { paths.len() }\nshowpaths *.txt",
        dir.path(),
    )
    .unwrap();
    assert_eq!(v, Value::Int(2));
}

#[test]
fn glob_excludes_dotfiles_by_default() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".hidden.txt"), "").unwrap();
    std::fs::write(dir.path().join("a.txt"), "").unwrap();
    std::fs::write(dir.path().join("b.txt"), "").unwrap();
    // Plain `*.txt` skips `.hidden.txt` (site/content/internals/language-conformance-contract.md): 2, not 3.
    let v = run_in(
        "fn f(...rest: list<path>) { rest.len() }\nf *.txt",
        dir.path(),
    )
    .unwrap();
    assert_eq!(v, Value::Int(2));
    // A dot-leading pattern opts back in.
    let v = run_in(
        "fn f(...rest: list<path>) { rest.len() }\nf .*.txt",
        dir.path(),
    )
    .unwrap();
    assert_eq!(v, Value::Int(1));
}

#[test]
fn alias_appends_later_flags_to_adapter_call() {
    // `alias gs = git status; (gs --short).cmd` must carry `--short`
    // through to the resolved argv (site/content/internals/language-conformance-contract.md), not drop it.
    let v = run("alias gs = git status\n(gs --short).cmd").unwrap();
    assert_eq!(v, Value::Str("git status --short".into()));
}

#[test]
fn run_unresolvable_extension_raises_runner_not_found() {
    // No `[runners]` entry and no shebang for `.zzz` → runner_not_found
    // (site/content/internals/values-streams-execution.md step 3), not a bare filesystem not_found.
    let e = run(r#"run("./definitely-not-a-real-script-xyz.zzz")"#).unwrap_err();
    assert_eq!(e.code, "runner_not_found");
}

#[test]
fn background_ampersand_yields_a_task() {
    // `cmd &` desugars to `spawn { cmd }` (site/content/internals/language-conformance-contract.md): yields a task.
    let v = run("let t = (echo hi &)\nt.await()\nt.is_done()").unwrap();
    assert_eq!(v, Value::Bool(true));
    // Value-position `&` produces a task handle directly.
    assert!(matches!(run("(echo hi &)").unwrap(), Value::Task(_)));
    // The awaited task's outcome is the command's stdout.
    assert_eq!(
        run("let t = (echo hi &)\nt.await().out").unwrap(),
        Value::Str("hi".into())
    );
}

#[test]
fn path_filesystem_methods_read_lines_and_metadata() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("data.txt"), b"alpha\nbeta\r\ngamma\n").unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();

    // `.read()` resolves relative to cwd and returns the whole file as str.
    assert_eq!(
        run_in(r#"path("data.txt").read()"#, dir.path()).unwrap(),
        Value::Str("alpha\nbeta\r\ngamma\n".into())
    );
    // `.read_bytes()` yields raw bytes.
    assert!(matches!(
        run_in(r#"path("data.txt").read_bytes()"#, dir.path()).unwrap(),
        Value::Bytes(b) if b.len() == 18
    ));
    // `.lines()` splits and strips CR, and composes with list methods.
    assert_eq!(
        run_in(r#"path("data.txt").lines()"#, dir.path()).unwrap(),
        Value::List(vec![
            Value::Str("alpha".into()),
            Value::Str("beta".into()),
            Value::Str("gamma".into()),
        ])
    );
    assert_eq!(
        run_in(r#"path("data.txt").lines().first(2)"#, dir.path()).unwrap(),
        Value::List(vec![Value::Str("alpha".into()), Value::Str("beta".into())])
    );
    // `.exists()`/`.is_file()`/`.is_dir()`.
    assert_eq!(
        run_in(r#"path("data.txt").exists()"#, dir.path()).unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        run_in(r#"path("nope.txt").exists()"#, dir.path()).unwrap(),
        Value::Bool(false)
    );
    assert_eq!(
        run_in(r#"path("data.txt").is_file()"#, dir.path()).unwrap(),
        Value::Bool(true)
    );
    assert_eq!(
        run_in(r#"path("sub").is_dir()"#, dir.path()).unwrap(),
        Value::Bool(true)
    );
    // `.size()` is a size.
    assert_eq!(
        run_in(r#"path("data.txt").size()"#, dir.path()).unwrap(),
        Value::Size(18)
    );
    // `.modified()` is a datetime.
    assert!(matches!(
        run_in(r#"path("data.txt").modified()"#, dir.path()).unwrap(),
        Value::DateTime(_)
    ));
    // A missing file surfaces `not_found`, not a panic.
    assert_eq!(
        run_in(r#"path("nope.txt").read()"#, dir.path())
            .unwrap_err()
            .code,
        "not_found"
    );
}

#[test]
fn oversized_sparse_path_read_is_typed_and_the_evaluator_recovers() {
    let directory = tempfile::tempdir().unwrap();
    let file = std::fs::File::create(directory.path().join("sparse.bin")).unwrap();
    file.set_len((crate::eval::path_access::MAX_PATH_READ_BYTES + 1) as u64)
        .unwrap();
    drop(file);

    let mut evaluator = Evaluator::new(directory.path().to_path_buf());
    let read = crate::syntax::parse(r#"path("sparse.bin").read()"#).unwrap();
    let error = evaluator.eval_program(&read).unwrap_err();
    assert_eq!(error.code, "path_read_limit");
    assert!(error.msg.contains("sparse.bin"));
    assert!(
        error
            .hint
            .as_deref()
            .is_some_and(|hint| hint.contains("stream"))
    );

    assert_eq!(
        evaluator
            .eval_program(&crate::syntax::parse("40 + 2").unwrap())
            .unwrap(),
        Value::Int(42),
        "rejecting an oversized eager read must leave the evaluator usable"
    );
}

#[test]
fn path_pure_component_methods() {
    // Pure component accessors need no filesystem.
    assert_eq!(
        run(r#"path("/a/b/file.txt").name()"#).unwrap(),
        Value::Str("file.txt".into())
    );
    assert_eq!(
        run(r#"path("/a/b/file.txt").stem()"#).unwrap(),
        Value::Str("file".into())
    );
    assert_eq!(
        run(r#"path("/a/b/file.txt").ext()"#).unwrap(),
        Value::Str("txt".into())
    );
    assert_eq!(
        run(r#"path("/a/b/file.txt").parent()"#).unwrap(),
        Value::Path("/a/b".into())
    );
    assert_eq!(
        run(r#"path("/a/b").join("c")"#).unwrap(),
        Value::Path("/a/b/c".into())
    );
    // `.ext()` of an extensionless name is null.
    assert_eq!(run(r#"path("/a/README").ext()"#).unwrap(), Value::Null);
}

#[test]
fn glob_value_behaves_as_collection() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.rs"), b"").unwrap();
    std::fs::write(dir.path().join("b.rs"), b"").unwrap();
    std::fs::write(dir.path().join("c.txt"), b"").unwrap();

    // `.len()` expands and counts (sorted, cwd-relative).
    assert_eq!(
        run_in(r#"glob("*.rs").len()"#, dir.path()).unwrap(),
        Value::Int(2)
    );
    // `.expand()` yields the sorted match list.
    assert_eq!(
        run_in(r#"glob("*.rs").expand().len()"#, dir.path()).unwrap(),
        Value::Int(2)
    );
    // `.pattern` (field and method) returns the source pattern.
    assert_eq!(
        run_in(r#"glob("*.rs").pattern"#, dir.path()).unwrap(),
        Value::Str("*.rs".into())
    );
    // `.map(...)` re-dispatches on the expanded list.
    assert_eq!(
        run_in(r#"glob("*.rs").map(.name())"#, dir.path()).unwrap(),
        Value::List(vec![Value::Str("a.rs".into()), Value::Str("b.rs".into())])
    );
    // `for x in <glob>` iterates the expanded matches. (The glob value is
    // parenthesized only to sidestep a parser limitation shared by every
    // `)`-terminated call in a for-in head — the iteration itself is the
    // glob-value path exercised here.)
    let (_out, captured) =
        run_capturing_in(r#"for f in (glob("*.rs")) { echo (f.name()) }"#, dir.path());
    let texts: Vec<Value> = captured.iter().map(out_of).collect();
    assert_eq!(
        texts,
        vec![Value::Str("a.rs".into()), Value::Str("b.rs".into())]
    );
}

/// `run_capturing`, but in an explicit cwd (for glob/fixture tests).
fn run_capturing_in(src: &str, cwd: &Path) -> (VResult<Value>, Vec<Value>) {
    use std::sync::{Arc, Mutex};
    let program = crate::syntax::parse(src).unwrap_or_else(|e| panic!("parse failed: {e}"));
    let mut ev = Evaluator::new(cwd.to_path_buf());
    let sink: Arc<Mutex<Vec<Value>>> = Arc::default();
    let sink2 = sink.clone();
    ev.set_statement_sink(Box::new(move |v: &Value| {
        sink2.lock().unwrap().push(v.clone())
    }));
    let out = ev.eval_program(&program);
    drop(ev);
    let captured = Arc::try_unwrap(sink).unwrap().into_inner().unwrap();
    (out, captured)
}

/// Regression (audit H1): `env.X` was gated by `env_read`, but a spawned child
/// inherited the whole daemon environment.
#[test]
fn child_env_is_filtered_by_env_read_for_scoped_principals() {
    let probe = r#"run("sh", "-c", "env | grep -E '^(TERM=h1|SHOAL_H1_SECRET=)'; exit 0").out"#;
    let program = crate::syntax::parse(probe).unwrap();
    let eval_with = |policy: Option<&str>| {
        let mut ev = Evaluator::new(std::env::current_dir().unwrap());
        ev.exec.shell.process_env.push((
            std::ffi::OsString::from("TERM"),
            std::ffi::OsString::from("h1-safe-base"),
        ));
        ev.exec.shell.process_env.push((
            std::ffi::OsString::from("SHOAL_H1_SECRET"),
            std::ffi::OsString::from("sk-demo-123"),
        ));
        if let Some(toml) = policy {
            ev.set_leash_policy(LeashPolicy::from_toml(toml).unwrap(), "agent");
        }
        format!("{:?}", ev.eval_program(&program).unwrap())
    };
    let unfiltered = eval_with(None);
    assert!(unfiltered.contains("sk-demo-123"), "{unfiltered}");
    assert!(
        eval_with(Some("[principal.agent]\nopaque='allow'\n")).contains("TERM=h1-safe-base")
            && !eval_with(Some("[principal.agent]\nopaque='allow'\n")).contains("SHOAL_H1_SECRET")
    );
    assert!(
        eval_with(Some(
            "[principal.agent]\nopaque='allow'\nenv_read=['SHOAL_H1_SECRET']\n"
        ))
        .contains("sk-demo-123")
    );
}
