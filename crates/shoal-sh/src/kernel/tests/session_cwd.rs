//! `session.cwd` wire contract.

use super::*;

#[test]
fn session_cwd_requires_attachment_and_returns_the_wire_path() {
    let kernel = Kernel::new();
    let (mut client, mut reader, _worker) = spawn(&kernel);
    let before = call(&mut client, &mut reader, 1, "session.cwd", json!({}));
    assert_eq!(
        before.error.expect("unattached is refused").code,
        NOT_ATTACHED
    );
    let attached = call(
        &mut client,
        &mut reader,
        2,
        "session.attach",
        json!({"local_auth":"local-human","client":{"kind":"test","tty":false}}),
    )
    .result
    .expect("attach");
    let cwd = call(&mut client, &mut reader, 3, "session.cwd", json!({}))
        .result
        .expect("attached cwd");
    assert_eq!(cwd, json!({"cwd": attached["cwd"]}));
}
