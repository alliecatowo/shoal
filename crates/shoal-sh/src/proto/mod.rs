//! Shoal's newline-framed JSON-RPC 2.0 wire contract (site/content/internals/language-conformance-contract.md).

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};

mod frame;
pub use frame::{
    MAX_FRAME_LEN, MAX_JSON_CONTAINER_ITEMS, MAX_JSON_DEPTH, MAX_JSON_KEY_BYTES, MAX_JSON_NODES,
    MAX_JSON_NUMBER_BYTES, read_frame, read_json_frame, validate_json_frame, write_frame,
};

pub const JSONRPC: &str = "2.0";
/// Maximum decoded content carried by one raw/blob retrieval response.
///
/// This is intentionally below the general 64 KiB encoded-value wall: JSON
/// escaping can expand a UTF-8 string by up to six times, while base64 expands
/// bytes by four thirds. Keeping the decoded page at 8 KiB therefore leaves a
/// hard safety margin for metadata and JSON-RPC framing in both cases.
pub const RAW_PAGE_MAX_BYTES: usize = 8 * 1024;
pub type RequestId = Value;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Request {
    pub jsonrpc: String,
    pub id: RequestId,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Notification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Response {
    pub jsonrpc: String,
    pub id: RequestId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// The complete `RpcError.code` taxonomy (site/content/internals/language-conformance-contract.md, site/content/internals/kernel-protocol.md's
/// "error codes" table). Every `RpcError` built anywhere in `shoal-kernel`
/// is constructed with one of these named constants rather than an inline
/// `-32XXX` literal — this module is the single place the mapping from
/// number to meaning lives, so it can't drift silently between call sites.
///
/// Two families, per JSON-RPC 2.0's own reserved ranges:
/// - `-32700..=-32600`: the spec's own pre-defined codes (documented here for
///   completeness; shoal-kernel itself only emits [`INVALID_REQUEST`],
///   [`METHOD_NOT_FOUND`], [`INVALID_PARAMS`], and [`INTERNAL_ERROR`] —
///   [`RPC_PARSE_ERROR`] is a framing-level error only the `shoal-mcp` stdio
///   bridge raises today; a `shoal-kernel` frame that fails to parse as JSON
///   never becomes an `RpcError` at all, it just ends the connection).
/// - `-32000..=-32099`: JSON-RPC's "implementation-defined server error"
///   band, which is where every shoal-kernel-specific code below lives.
///
/// A handful of these numbers are **overloaded** — reused across call sites
/// whose meanings are related but not identical (most notably
/// [`LEASH_DENIED`]). Each doc comment below says so explicitly; this is a
/// pure refactor of pre-existing behavior, not a new design decision, so the
/// overloads are preserved rather than split into new codes (wire codes must
/// stay byte-identical — see the crate's `wire_codes_match_taxonomy` test).
pub mod error_code {
    // --- JSON-RPC 2.0 spec-reserved codes ---

    /// Invalid JSON was received (frame-level parse failure). Not raised by
    /// `shoal-kernel` (a bad frame just ends the connection via `io::Error`
    /// before any `RpcError` exists); `shoal-mcp`'s stdio bridge uses this
    /// code when *its* line-framed JSON fails to parse.
    pub const RPC_PARSE_ERROR: i32 = -32700;
    /// The request was not a valid JSON-RPC 2.0 envelope (today: the wrong
    /// `jsonrpc` version string).
    pub const INVALID_REQUEST: i32 = -32600;
    /// The requested method name has no handler in `Kernel::dispatch`.
    pub const METHOD_NOT_FOUND: i32 = -32601;
    /// The method's params failed to decode into the expected shape, or an
    /// enum-like field (`exec`'s `mode`, `value.get`'s `format`) held a value
    /// outside its accepted set, or a param violated a scoping rule (e.g.
    /// `events.publish` off a non-`user.*` channel).
    pub const INVALID_PARAMS: i32 = -32602;
    /// An unexpected local failure the caller couldn't have prevented
    /// (serialization, journal I/O). Also (overloaded) used for
    /// `events.subscribe` without a live connection to subscribe on, which is
    /// a caller/environment condition rather than a genuine internal bug.
    pub const INTERNAL_ERROR: i32 = -32603;

    // --- shoal-kernel server-error range (-32000..=-32099) ---

    /// No session is attached on this connection yet. Every handler but
    /// `session.attach`, `parse`, and `complete` requires one. (`cap.request`
    /// and `journal.query`, once exempt, now require attachment too — HR-D1/D4.)
    pub const NOT_ATTACHED: i32 = -32000;
    /// The submitted shoal *source* failed to parse (`shoal_sh::syntax::parse`).
    /// Distinct from [`RPC_PARSE_ERROR`]: this is a language-level parse
    /// error carried as a normal RPC error, not a wire-framing failure.
    pub const PARSE_ERROR: i32 = -32001;
    /// Evaluating the parsed source raised a shoal-language error. The
    /// raised `ErrorVal` is still addressable afterward via the `out[n]`
    /// transcript ref carried in the error's `data`.
    pub const RAISED: i32 = -32002;
    /// The `ref`/`hash` named by `value.get` or `blob.get` doesn't name
    /// anything this session's transcript (or the journal/CAS) knows about,
    /// or a CAS-backed bytes ref failed to resolve its stored content.
    pub const UNKNOWN_REF: i32 = -32004;
    /// A `value.get` request's `path`, `slice`, or `format` doesn't match
    /// the shape of the value it targets (bad field path, an out-of-kind
    /// slice, or a `format` the value's type doesn't support).
    pub const BAD_PATH_OR_SLICE: i32 = -32005;
    /// The leash policy forbids the requested operation. **Overloaded**
    /// across three related-but-distinct conditions (see
    /// `site/content/internals/kernel-protocol.md`'s error-codes table): a plain
    /// `Verdict::Deny` on `exec {mode:"run"}`; a `plan_ref`/task lookup
    /// (`plan.get`/`plan.apply`) that names a plan belonging to a different
    /// principal/session; and an `exec {mode:"approved"}` re-entry that
    /// fails to verify against a stored, approved plan for this
    /// session/principal.
    pub const LEASH_DENIED: i32 = -32010;
    /// The leash policy requires explicit approval
    /// (`Verdict::ApprovalRequired`) before this plan/effect set may run —
    /// `plan` it, then `cap.request`, then re-`exec` with `mode:"approved"`.
    pub const APPROVAL_REQUIRED: i32 = -32011;
    /// The named `plan_ref` (`plan.get`/`plan.apply`/`cap.request`) is
    /// unknown or has expired.
    pub const UNKNOWN_PLAN: i32 = -32012;
    /// Task suspend/resume is unavailable for the requested execution form or
    /// state, such as evaluator-only work with no active child process group.
    pub const TASK_CONTROL_UNAVAILABLE: i32 = -32020;
    /// The named `task` ref is unknown, or belongs to another session.
    pub const UNKNOWN_TASK: i32 = -32021;
    /// The named `pty_id` (`pty.send`/`pty.read`/`pty.resize`/`pty.close`) is
    /// unknown, already closed, or belongs to another session.
    pub const UNKNOWN_PTY: i32 = -32022;
    /// A `pty.open` could not spawn the requested program on a PTY — the
    /// program was not resolvable, the sandbox could not be applied, or PTY/
    /// spawn plumbing failed (the underlying `io::Error` travels in the message).
    pub const PTY_SPAWN_FAILED: i32 = -32023;
    /// Bearer-token authentication failed on `session.attach`: either this
    /// kernel has no `TokenStore` configured at all (an ephemeral kernel),
    /// or the given token is missing/expired/revoked.
    pub const AUTH_FAILED: i32 = -32030;
    /// A configured kernel resource quota was reached. The error data names
    /// the specific connection/task/PTY/subscription limit.
    pub const QUOTA_EXCEEDED: i32 = -32040;
}

impl Response {
    pub fn ok(id: RequestId, value: impl Serialize) -> Self {
        match serde_json::to_value(value) {
            Ok(result) => Self {
                jsonrpc: JSONRPC.into(),
                id,
                result: Some(result),
                error: None,
            },
            Err(error) => Self::err(
                id,
                error_code::INTERNAL_ERROR,
                format!("failed to serialize RPC result: {error}"),
                None,
            ),
        }
    }
    pub fn err(id: RequestId, code: i32, message: impl Into<String>, data: Option<Value>) -> Self {
        Self {
            jsonrpc: JSONRPC.into(),
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
                data,
            }),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(transparent)]
pub struct Ref(pub String);

impl Ref {
    pub fn new(kind: &str, id: impl std::fmt::Display) -> Self {
        Self(format!("{kind}:{id}"))
    }
    pub fn kind(&self) -> Option<&str> {
        self.0.split_once(':').map(|x| x.0)
    }
}

/// Stable identity of a live stream pipeline retained by a kernel session.
/// `path` addresses a stream nested under the transcript value (for example
/// an outcome's `out`) without pretending that the stream itself is serializable.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct StreamCursorRef {
    pub r#ref: Ref,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "$", rename_all = "snake_case")]
pub enum WireValue {
    Null,
    Bool {
        v: bool,
    },
    Int {
        v: i64,
    },
    Float {
        v: f64,
    },
    Str {
        v: String,
    },
    Size {
        v: u64,
    },
    Duration {
        v: i64,
    },
    Bytes {
        v: String,
    },
    Path {
        v: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        raw: Option<String>,
    },
    List {
        v: Vec<WireValue>,
    },
    Record {
        v: BTreeMap<String, WireValue>,
    },
    /// Columnar per site/content/internals/language-conformance-contract.md: every row contributes to every column (missing
    /// cells encode as `null`), so `cols[c].len() == n` for every column.
    Table {
        cols: BTreeMap<String, Vec<WireValue>>,
        n: usize,
    },
    Outcome {
        status: Option<i32>,
        ok: bool,
        signal: Option<String>,
        /// True only when this outcome's bytes were already emitted live by
        /// the interactive PTY tee. Builtins and captured commands are false.
        #[serde(default)]
        streamed: bool,
        out: Box<WireValue>,
        /// Lossy UTF-8 of stderr — not a CAS ref; large payloads are still
        /// truncated at the journal layer, this is the live wire copy.
        err: String,
        dur_ns: i64,
        pid: u32,
        cmd: String,
        /// Source span of the invocation (site/content/internals/kernel-protocol.md). `None` when the
        /// outcome carries no source anchor (e.g. a value reconstructed from
        /// the journal); omitted from the wire when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        span: Option<WireSpan>,
    },
    Error {
        code: String,
        msg: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        span: Option<WireSpan>,
        #[serde(skip_serializing_if = "Option::is_none")]
        hint: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        stderr: Option<String>,
    },
    #[serde(rename = "datetime")]
    DateTime {
        /// RFC 3339.
        v: String,
    },
    Time {
        /// `HH:MM:SS`, 24h.
        v: String,
    },
    Glob {
        pattern: String,
    },
    Regex {
        src: String,
    },
    Range {
        start: i64,
        end: i64,
        inclusive: bool,
    },
    Task {
        id: u64,
        done: bool,
    },
    Closure {
        /// Display form; closures are not wire-invocable in v0.1.
        repr: String,
    },
    /// A live, single-consumption stream. Kernel/session projections include a
    /// cursor that can be driven with `stream.pull` and released with
    /// `stream.close`; context-free projections may omit it.
    Stream {
        label: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<StreamCursorRef>,
    },
    /// Redaction by construction (site/content/internals/language-conformance-contract.md): never the secret material.
    Secret {
        name: String,
    },
    /// Alias / partial command application (`Value::CmdRef`). Not further
    /// structural in v0.1 — just its display form.
    Cmd {
        repr: String,
    },
    /// The elision rule (site/content/internals/kernel-protocol.md): withheld payload. Shape (type,
    /// count, table schema, a small preview, and a human-render head) always
    /// travels; the full value is fetchable via `value.get`/`shoal_get` on
    /// `uri` (with an explicit `elide` budget, or a field-path/slice).
    Ref {
        uri: String,
        of: String,
        n: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        cols: Option<BTreeMap<String, String>>,
        preview: Box<WireValue>,
        render_head: String,
    },
}

/// Byte-offset span into source, mirrors `shoal_sh::ast::Span` on the wire
/// without pulling in an AST dependency here.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct WireSpan {
    pub start: u32,
    pub end: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WirePath {
    pub display: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
}

impl WirePath {
    pub fn encode(path: &OsStr) -> Self {
        let bytes = path.as_bytes();
        match std::str::from_utf8(bytes) {
            Ok(text) => Self {
                display: text.into(),
                raw: None,
            },
            Err(_) => Self {
                display: path.to_string_lossy().into_owned(),
                raw: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
            },
        }
    }
    pub fn decode(&self) -> Result<OsString, base64::DecodeError> {
        Ok(match &self.raw {
            Some(raw) => OsString::from_vec(base64::engine::general_purpose::STANDARD.decode(raw)?),
            None => OsString::from(&self.display),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ClientInfo {
    pub kind: String,
    pub tty: bool,
}

/// Local authentication requested by a client that does not present a bearer
/// token. Restricted agent is the safe default for headless bridges; local
/// human is an explicit same-user trust-root opt-in.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum LocalAuthMode {
    #[default]
    RestrictedAgent,
    LocalHuman,
}

/// Additive security-negotiation fields returned by hardened kernels from
/// `session.attach`. They remain a standalone wire projection so older Rust
/// callers constructing [`AttachResult`] are source-compatible while clients
/// can fail closed when an older kernel silently ignores `local_auth`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AttachSecurityMetadata {
    pub auth_mode: LocalAuthMode,
    pub session_isolation: String,
    pub security_epoch: u32,
}

/// Bumped when attachment authority semantics change incompatibly. Epoch 2
/// makes explicit that a bearer profile named `local-human` is not evidence
/// of human presence and carries no implicit approval/admin authority.
pub const ATTACH_SECURITY_EPOCH: u32 = 2;
pub const PRINCIPAL_SESSION_ISOLATION: &str = "principal";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AttachParams {
    pub session: Option<String>,
    pub token: Option<String>,
    pub client: ClientInfo,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachResult {
    pub session: String,
    pub principal: String,
    pub caps: Value,
    pub cwd: WirePath,
    pub env_hash: String,
    pub ast_version: u32,
    /// Whether the leash actually enforces (site/content/internals/language-conformance-contract.md tier honesty) — a client
    /// learns at attach time if the wall is real (site/content/internals/kernel-protocol.md).
    #[serde(default)]
    pub caps_enforced: bool,
    /// Spawn-time OS enforcement forecast. This is deliberately separate from
    /// `caps_enforced`: planning never means a backend is already active.
    #[serde(default)]
    pub enforcement: EnforcementPreview,
    /// The kernel's default elision thresholds, so a client knows the budget
    /// before it tightens/loosens per call.
    #[serde(default)]
    pub elide_defaults: Value,
    /// Channels this session may subscribe to / read (site/content/internals/kernel-protocol.md).
    #[serde(default)]
    pub channels: Vec<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParseParams {
    pub src: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecParams {
    pub src: String,
    #[serde(default = "run_mode")]
    pub mode: String,
    #[serde(default = "stmt_position")]
    pub position: String,
    #[serde(default, rename = "async", alias = "background")]
    pub asynchronous: bool,
    /// Wall-clock cap (site/content/internals/kernel-protocol.md): when a synchronous `run` exceeds
    /// this, the kernel converts it to a background task and returns a task
    /// ref instead of blocking the caller's context.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Hard execution budget. Unlike `timeout_ms`, expiry requests task
    /// cancellation and remains visible on the task record. The kernel clamps
    /// extreme values to its server ceiling.
    #[serde(default)]
    pub deadline_ms: Option<u64>,
    /// Per-call elision budget (site/content/internals/kernel-protocol.md). Tightens or loosens the
    /// kernel defaults; never loosens past the hard cap (64 KiB).
    #[serde(default)]
    pub elide: Option<ElideSpec>,
    /// Required with `mode: "approved"`: the stored plan this execution was
    /// approved under. `"approved"` is `plan.apply`'s re-entry, not a
    /// caller-assertable privilege — the kernel verifies the named plan is
    /// approved for the calling session/principal and carries the same
    /// source before skipping the leash verdict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_ref: Option<String>,
}

/// Per-call override of the elision thresholds (site/content/internals/kernel-protocol.md). Any field
/// left `None` keeps the kernel default for that dimension. `max_bytes` is
/// always clamped to the hard cap (64 KiB) — a misbehaving agent cannot ask
/// its way out of the wall.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct ElideSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rows: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_items: Option<usize>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskParams {
    pub task: Ref,
}

/// `task.output` reads live task output from a byte offset.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskOutputParams {
    pub task: Ref,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
}

/// `task.await` has a bounded connection-worker wait. The task itself keeps
/// running when the wait budget expires.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskAwaitParams {
    pub task: Ref,
    /// Omitted uses the kernel default, zero is a nonblocking snapshot, and
    /// oversized values are clamped to the server's hard wait ceiling.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}
/// `pty.open` (site/content/internals/kernel-protocol.md): spawn an interactive program on a real PTY
/// as a long-lived, keyed kernel session with a `vt100`-rendered screen.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PtyOpenParams {
    pub cmd: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub cols: Option<u16>,
    #[serde(default)]
    pub rows: Option<u16>,
    /// Extra environment overrides layered onto the session's environment.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// `pty.read`/`pty.close` — identify a live PTY session by its `pty:{id}` ref.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PtyRefParams {
    pub pty_id: Ref,
}

/// `pty.send` — deliver input to a PTY. `input` accepts a raw string, an
/// object (`{"key":"Enter"}` / `{"text":"…"}` / `{"bytes":"<base64>"}`), or an
/// array mixing those, so an agent can express "type `i`, `hello`, Escape,
/// `:wq`, Enter" in one call (the key-name protocol; site/content/internals/kernel-protocol.md).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PtySendParams {
    pub pty_id: Ref,
    pub input: Value,
}

/// `pty.resize` — change a live PTY's window size (and its emulator grid).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PtyResizeParams {
    pub pty_id: Ref,
    pub cols: u16,
    pub rows: u16,
}

/// Operations that are useful for a task at the instant its record is read.
/// These are advisory: process-backed work can start or finish immediately
/// after the snapshot, so control calls must still handle an availability
/// error.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct TaskControls {
    pub cancel: bool,
    pub suspend: bool,
    pub resume: bool,
    pub active_process_groups: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRecord {
    pub task: Ref,
    pub session: String,
    pub state: String,
    pub started_ns: i64,
    pub finished_ns: Option<i64>,
    pub result_ref: Option<Ref>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub error: Option<RpcError>,
    /// Effective hard execution budget installed for this task, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    /// True only when the deadline watchdog, rather than an explicit client
    /// cancellation, requested termination.
    #[serde(default)]
    pub deadline_exceeded: bool,
    /// Race-honest control discovery for `task.cancel/suspend/resume`.
    #[serde(default)]
    pub controls: TaskControls,
}
fn run_mode() -> String {
    "run".into()
}
fn stmt_position() -> String {
    "stmt".into()
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecResult {
    pub r#ref: Ref,
    pub value: Option<WireValue>,
    pub render: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanApplyParams {
    pub plan_ref: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapRequestParams {
    pub plan_ref: Option<String>,
    #[serde(default)]
    pub effects: Vec<Value>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanResult {
    pub plan_ref: String,
    pub effects: Vec<Value>,
    pub reversibility: String,
    pub verdict: String,
    pub approval_pending: bool,
    /// Honest per-dimension forecast for the principal that owns this plan.
    #[serde(default)]
    pub enforcement: EnforcementPreview,
}

/// What the kernel can enforce for a principal's next external spawn. Actual
/// activation is still returned by the executor after a child is launched.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct EnforcementPreview {
    pub available_tier: String,
    pub activation: String,
    pub filesystem_requested: bool,
    pub filesystem_enforceable: bool,
    pub network_scope_requested: bool,
    pub network_enforceable: bool,
    pub spawn_pin_requested: bool,
    pub spawn_pin_atomic: bool,
    #[serde(default)]
    pub process_limits_requested: bool,
    #[serde(default)]
    pub process_limits_enforceable: bool,
    pub hermetic: bool,
    pub spawn_disposition: String,
    #[serde(default)]
    pub limitations: Vec<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValueGetParams {
    pub r#ref: Ref,
    pub path: Option<String>,
    pub slice: Option<[usize; 2]>,
    #[serde(default)]
    pub elide: Option<ElideSpec>,
    /// Response shape (site/content/internals/kernel-protocol.md): `"json"` (default) returns the
    /// `$`-tagged wire value; `"render"` returns the human render string;
    /// `"raw"` returns a str verbatim / bytes base64 (other types error).
    #[serde(default)]
    pub format: Option<String>,
    /// Preferred display width for `format:"render"`. Servers clamp this to
    /// a defensive range; omitted requests retain the historical 80 columns.
    #[serde(default)]
    pub width: Option<usize>,
}

/// `blob.get` — retrieve one bounded byte page from an owner-scoped CAS blob.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlobGetParams {
    pub hash: String,
    /// Byte offset in the uncompressed content. Omitted means zero.
    #[serde(default)]
    pub offset: Option<u64>,
    /// Requested byte count. The server clamps this to
    /// [`RAW_PAGE_MAX_BYTES`]. Omitted requests one maximum-size page.
    #[serde(default)]
    pub length: Option<u64>,
}

/// `stream.pull` — pull a bounded batch from a session-owned live stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamPullParams {
    pub cursor: StreamCursorRef,
    #[serde(default)]
    pub limit: Option<usize>,
    /// Total wall-clock wait for this batch. The kernel clamps this to one
    /// second; omitted means a non-blocking poll.
    #[serde(default)]
    pub wait_ms: Option<u64>,
    /// Hard RPC execution deadline, independent of source wait. A timed-out
    /// cursor is cancelled and detached. Omitted defaults to one second.
    #[serde(default)]
    pub deadline_ms: Option<u64>,
    #[serde(default)]
    pub elide: Option<ElideSpec>,
}

/// `stream.close` — drop the retained pipeline and release its resources.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamCloseParams {
    pub cursor: StreamCursorRef,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamItem {
    pub seq: u64,
    pub r#ref: Ref,
    pub value: WireValue,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamPullResult {
    pub cursor: StreamCursorRef,
    pub items: Vec<StreamItem>,
    pub done: bool,
    pub timed_out: bool,
    /// A source/combinator error terminates the cursor but does not discard
    /// earlier items already pulled into the same batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<WireValue>,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct JournalQueryParams {
    pub since: Option<i64>,
    /// Upper time bound (ns since epoch); entries with `ts > until` are
    /// dropped. Filtered in the kernel, above the journal store.
    pub until: Option<i64>,
    pub principal: Option<String>,
    /// Exact semantic entry kind: `statement`, `exec`, or `approval`.
    pub kind: Option<String>,
    pub head: Option<String>,
    pub ok: Option<bool>,
    /// Keep only entries whose effect set contains every listed effect kind
    /// (e.g. `["fs.write","opaque"]`). Kernel-side post-filter.
    #[serde(default)]
    pub effects: Option<Vec<String>>,
    /// Maximum rows to return. **Semantics (see kernel RPC reference):**
    /// omitted/`null` → the kernel's default page size; explicit `0` → **zero
    /// rows** (an empty page, never "unbounded"); any value is clamped down to
    /// the kernel's server-side maximum page size. The distinction between
    /// omitted and an explicit `0` is exactly why this is an `Option`: a bare
    /// `usize` whose serde default is `0` cannot tell "no limit given" apart
    /// from "give me nothing".
    #[serde(default)]
    pub limit: Option<usize>,
}

/// `events.read` — pull the buffered tail of a channel (site/content/internals/kernel-protocol.md).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventsReadParams {
    pub channel: String,
    /// Exclusive cursor. A bounded response reports `page.next_since` when
    /// more events remain; pass that value back to continue forward.
    #[serde(default)]
    pub since: Option<u64>,
    /// Requested forward-page length. Omitted uses the server default,
    /// explicit zero returns no events, and oversized values are clamped to
    /// the server maximum before any journal query or allocation.
    #[serde(default)]
    pub limit: Option<usize>,
}

/// `events.publish` — publish to a `user.*` channel (site/content/internals/kernel-protocol.md).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventsPublishParams {
    pub channel: String,
    pub payload: Value,
}

/// `events.subscribe` / `events.unsubscribe` (site/content/internals/kernel-protocol.md).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventsSubParams {
    pub channel: String,
    #[serde(default)]
    pub since: Option<u64>,
}

/// One event on a channel — `seq` is monotonic per channel (site/content/internals/kernel-protocol.md).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Event {
    pub channel: String,
    pub seq: u64,
    pub ts: i64,
    pub payload: Value,
}

/// `complete {src, cursor?}` — completion candidates at a cursor byte offset.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompleteParams {
    pub src: String,
    #[serde(default)]
    pub cursor: Option<usize>,
}

/// `explain {src|ast}` — derived AST + effects + reversibility without running.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExplainParams {
    #[serde(default)]
    pub src: Option<String>,
    #[serde(default)]
    pub ast: Option<Value>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JournalOutput {
    pub kind: String,
    pub hash: String,
    pub len: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JournalEntry {
    pub id: i64,
    /// Semantic role: `statement`, `exec`, or `approval`.
    #[serde(default)]
    pub kind: Option<String>,
    /// Owning coarse execution id for statement rows, when recorded.
    #[serde(default)]
    pub parent_id: Option<i64>,
    pub session: String,
    pub principal: String,
    pub ts: i64,
    pub dur_ns: Option<i64>,
    pub cwd: WirePath,
    pub src: String,
    pub ast: Value,
    pub effects: Value,
    pub status: Option<i32>,
    pub ok: Option<bool>,
    pub opaque: bool,
    pub outputs: Vec<JournalOutput>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Serializer;
    use std::io::{self, Read};
    #[test]
    fn frames_are_newline_delimited() {
        let response = Response::ok(Value::from(1), serde_json::json!({"ok":true}));
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &response).unwrap();
        assert_eq!(bytes.last(), Some(&b'\n'));
        let decoded: Response = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(decoded, response);
    }

    #[test]
    fn response_serialization_failure_becomes_a_wire_error() {
        struct Fails;
        impl Serialize for Fails {
            fn serialize<S>(&self, _serializer: S) -> Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                Err(serde::ser::Error::custom("hostile serializer"))
            }
        }

        let response = Response::ok(Value::from(7), Fails);
        let error = response.error.expect("serialization must fail closed");
        assert_eq!(error.code, error_code::INTERNAL_ERROR);
        assert!(error.message.contains("hostile serializer"));
        assert!(response.result.is_none());
    }

    #[test]
    fn attach_security_metadata_has_stable_wire_spellings() {
        assert_eq!(
            serde_json::to_value(LocalAuthMode::RestrictedAgent).unwrap(),
            serde_json::json!("restricted-agent")
        );
        assert_eq!(
            serde_json::to_value(LocalAuthMode::LocalHuman).unwrap(),
            serde_json::json!("local-human")
        );
        let metadata = AttachSecurityMetadata {
            auth_mode: LocalAuthMode::RestrictedAgent,
            session_isolation: PRINCIPAL_SESSION_ISOLATION.into(),
            security_epoch: ATTACH_SECURITY_EPOCH,
        };
        assert_eq!(
            serde_json::to_value(metadata).unwrap(),
            serde_json::json!({
                "auth_mode": "restricted-agent",
                "session_isolation": "principal",
                "security_epoch": 2,
            })
        );
    }

    #[test]
    fn read_frame_rejects_unterminated_unbounded_input() {
        struct Infinite;

        impl Read for Infinite {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                buf.fill(b'x');
                Ok(buf.len())
            }
        }

        let mut reader = io::BufReader::new(Infinite);
        let error = read_frame(&mut reader)
            .expect_err("an unterminated oversized frame must fail without unbounded buffering");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("16 MiB"), "{error}");
    }

    #[test]
    fn read_frame_rejects_a_single_oversized_line() {
        let mut body = "x".repeat(MAX_FRAME_LEN + 1024);
        body.push('\n');
        let mut reader = io::BufReader::new(body.as_bytes());
        let error = read_frame(&mut reader).expect_err("an oversized frame must fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("16 MiB"), "{error}");
    }

    #[test]
    fn read_frame_still_reads_a_normal_frame() {
        let request = Request {
            jsonrpc: JSONRPC.into(),
            id: Value::from(1),
            method: "parse".into(),
            params: serde_json::json!({"src": "1 + 1"}),
        };
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &request).unwrap();
        let mut reader = io::BufReader::new(bytes.as_slice());
        assert_eq!(read_frame(&mut reader).unwrap(), Some(request));
        assert!(read_frame(&mut reader).unwrap().is_none());
    }

    #[test]
    fn non_utf8_path_roundtrips() {
        let original = OsString::from_vec(vec![b'a', 0xff, b'b']);
        let wire = WirePath::encode(&original);
        assert!(wire.raw.is_some());
        assert_eq!(wire.decode().unwrap(), original);
    }

    #[test]
    fn blob_get_params_decode_additive_range_fields() {
        let legacy: BlobGetParams =
            serde_json::from_value(serde_json::json!({"hash":"abc123"})).unwrap();
        assert_eq!(legacy.hash, "abc123");
        assert_eq!(legacy.offset, None);
        assert_eq!(legacy.length, None);

        let paged: BlobGetParams = serde_json::from_value(serde_json::json!({
            "hash":"abc123",
            "offset": u64::MAX,
            "length": u64::MAX,
        }))
        .unwrap();
        assert_eq!(paged.offset, Some(u64::MAX));
        assert_eq!(paged.length, Some(u64::MAX));
    }

    #[test]
    fn legacy_plan_result_defaults_the_enforcement_preview() {
        let plan: PlanResult = serde_json::from_value(serde_json::json!({
            "plan_ref": "plan:legacy",
            "effects": [],
            "reversibility": "reversible",
            "verdict": "allow",
            "approval_pending": false
        }))
        .unwrap();
        assert_eq!(plan.enforcement, EnforcementPreview::default());
    }

    #[test]
    fn legacy_task_record_defaults_to_no_advertised_controls() {
        let record: TaskRecord = serde_json::from_value(serde_json::json!({
            "task": "task:1",
            "session": "session",
            "state": "running",
            "started_ns": 1,
            "finished_ns": null,
            "result_ref": null,
            "error": null
        }))
        .unwrap();
        assert_eq!(record.controls, TaskControls::default());
    }

    /// Locks the wire contract (refactor guard): every named `error_code`
    /// constant must keep meaning the exact numeric code shoal-kernel's
    /// handlers emitted before this taxonomy existed. Centralizing the
    /// constants must never silently renumber a code on the wire.
    #[test]
    fn error_code_constants_match_pinned_wire_values() {
        use error_code::*;
        assert_eq!(RPC_PARSE_ERROR, -32700);
        assert_eq!(INVALID_REQUEST, -32600);
        assert_eq!(METHOD_NOT_FOUND, -32601);
        assert_eq!(INVALID_PARAMS, -32602);
        assert_eq!(INTERNAL_ERROR, -32603);
        assert_eq!(NOT_ATTACHED, -32000);
        assert_eq!(PARSE_ERROR, -32001);
        assert_eq!(RAISED, -32002);
        assert_eq!(UNKNOWN_REF, -32004);
        assert_eq!(BAD_PATH_OR_SLICE, -32005);
        assert_eq!(LEASH_DENIED, -32010);
        assert_eq!(APPROVAL_REQUIRED, -32011);
        assert_eq!(UNKNOWN_PLAN, -32012);
        assert_eq!(TASK_CONTROL_UNAVAILABLE, -32020);
        assert_eq!(UNKNOWN_TASK, -32021);
        assert_eq!(UNKNOWN_PTY, -32022);
        assert_eq!(PTY_SPAWN_FAILED, -32023);
        assert_eq!(AUTH_FAILED, -32030);
        assert_eq!(QUOTA_EXCEEDED, -32040);
    }
}
