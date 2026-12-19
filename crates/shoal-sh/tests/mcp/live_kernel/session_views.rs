//! Live session views: the working directory and running-task output.

use super::*;

/// site/content/internals/kernel-protocol.md (`shoal://session/cwd`): the view is read from the
/// session evaluator on every request, so it follows `cd` after attach.
#[test]
fn mcp_session_cwd_resource_follows_cd() {
    let live = LiveKernel::start();
    let mut facade = Facade::connect(&live.config()).unwrap();
    let target = tempfile::tempdir().unwrap();
    let target = target.path().canonicalize().unwrap();

    let before = read_resource(&mut facade, "shoal://session/cwd")["structuredContent"].clone();
    let result = call_tool(
        &mut facade,
        "shoal_exec",
        json!({"src": format!("cd \"{}\"", target.display())}),
    );
    assert_ne!(result["isError"], true, "cd failed: {result}");
    let after = read_resource(&mut facade, "shoal://session/cwd")["structuredContent"].clone();

    assert_ne!(before, after, "cwd view must follow cd");
    assert!(
        after.to_string().contains(&*target.to_string_lossy()),
        "cwd view names the new directory: {after}"
    );
}

/// site/content/internals/kernel-protocol.md (`task.output`): a running task's output is readable
/// before it finishes, and `?offset=` continues where the last page stopped.
#[test]
fn mcp_task_output_streams_while_the_task_runs() {
    let live = LiveKernel::start();
    let mut facade = Facade::connect(&live.config()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let gate = dir.path().join("gate");
    let script = format!(
        "echo first; while [ ! -e {} ]; do sleep 0.05; done; echo second",
        gate.display()
    );
    let started = call_tool(
        &mut facade,
        "shoal_exec",
        json!({"src": format!("run(\"sh\", \"-c\", \"{script}\")"), "background": true}),
    );
    let task = started["structuredContent"]["task"]
        .as_str()
        .unwrap_or_else(|| panic!("background exec returns a task: {started}"));
    let id = task.strip_prefix("task:").unwrap();
    let uri = format!("shoal://task/{id}/out");

    let wait_for = |facade: &mut Facade, uri: &str, ready: &dyn Fn(&Value) -> bool| {
        for _ in 0..200 {
            let value = read_resource(facade, uri)["structuredContent"].clone();
            if ready(&value) {
                return value;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        panic!("timed out reading {uri}");
    };
    let running = wait_for(&mut facade, &uri, &|v| v["output"]["text"] == "first\n");
    assert_eq!(running["output"]["eof"], false, "{running}");
    let next = running["output"]["next_offset"].as_u64().unwrap();

    std::fs::write(&gate, "").unwrap();
    let rest = wait_for(&mut facade, &format!("{uri}?offset={next}"), &|v| {
        v["eof"] == true
    });
    assert_eq!(rest["text"], "second\n", "{rest}");
}
