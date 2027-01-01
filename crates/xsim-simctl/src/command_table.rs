//! Single source of truth for typed `simctl` CLI, RPC (`xtoolbox serve` / JSON-RPC 2.0),
//! and MCP tool definitions + JSON Schemas.

use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::execute::{SimctlContext, SimctlOutcome, execute_simctl, push_fmt};
use crate::pbsync::HOST;
use crate::{
    EXIT_INVALID_DEVICE, EXIT_INVALID_STATE, EXIT_UNSUPPORTED, EXIT_USAGE, SimctlCommand,
    parse_simctl_args,
};

/// JSON Schema primitive/container type for a command parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamKind {
    String,
    Boolean,
    Integer,
    Number,
    StringList,
    JsonOrString,
}

/// How a typed parameter maps into `simctl` CLI argv / stdin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliBinding {
    Positional,
    BoolFlag(&'static str),
    ValueFlag(&'static str),
    Variadic,
    StdinRaw { push_dash: bool },
    StdinJsonOrDash,
}

/// Typed schema and CLI binding for one command parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParamSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub kind: ParamKind,
    pub required: bool,
    pub enum_values: &'static [&'static str],
    pub binding: CliBinding,
}

/// MCP tool safety/idempotency classification serialized as standard `ToolAnnotations`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolSafety {
    ReadOnly,
    Mutating,
    IdempotentMutating,
    Destructive,
}

impl ToolSafety {
    /// Convert to standard MCP `annotations` JSON object.
    #[must_use]
    pub fn to_annotations_json(self) -> Value {
        match self {
            Self::ReadOnly => json!({
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false,
            }),
            Self::Mutating => json!({
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": false,
                "openWorldHint": false,
            }),
            Self::IdempotentMutating => json!({
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false,
            }),
            Self::Destructive => json!({
                "readOnlyHint": false,
                "destructiveHint": true,
                "idempotentHint": false,
                "openWorldHint": false,
            }),
        }
    }
}

/// Unified command definition shared across CLI, RPC, and MCP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    pub cli_verb: &'static str,
    pub rpc_method: &'static str,
    pub mcp_name: &'static str,
    pub category: &'static str,
    pub summary: &'static str,
    pub usage: &'static str,
    pub fixed_prefix: &'static [&'static str],
    pub fixed_suffix: &'static [&'static str],
    pub is_primary_cli: bool,
    pub reads_stdin: bool,
    pub safety: ToolSafety,
    pub params: &'static [ParamSpec],
    pub result_key: Option<&'static str>,
}

/// Structured error returned by typed command validation or execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RpcCallError {
    pub code: i32,
    pub exit_code: i32,
    pub message: String,
}

const READ_ONLY: ToolSafety = ToolSafety::ReadOnly;
const MUTATING: ToolSafety = ToolSafety::Mutating;
const IDEMPOTENT_MUT: ToolSafety = ToolSafety::IdempotentMutating;
const DESTRUCTIVE: ToolSafety = ToolSafety::Destructive;

const P_DEVICE_REQ: ParamSpec = ParamSpec {
    name: "device",
    description: "Device UDID, case-insensitive name, or 'booted'",
    kind: ParamKind::String,
    required: true,
    enum_values: &[],
    binding: CliBinding::Positional,
};

const P_TARGET_REQ: ParamSpec = ParamSpec {
    name: "target",
    description: "Device selector (UDID, name, 'booted', or scope keyword)",
    kind: ParamKind::String,
    required: true,
    enum_values: &[],
    binding: CliBinding::Positional,
};

const P_ARGS_OPT: ParamSpec = ParamSpec {
    name: "args",
    description: "Trailing positional arguments or flags",
    kind: ParamKind::StringList,
    required: false,
    enum_values: &[],
    binding: CliBinding::Variadic,
};

const PARAMS_LIST: &[ParamSpec] = &[
    ParamSpec {
        name: "filter",
        description: "Optional inventory section filter",
        kind: ParamKind::String,
        required: false,
        enum_values: &["devices", "devicetypes", "runtimes", "pairs"],
        binding: CliBinding::Positional,
    },
    ParamSpec {
        name: "available",
        description: "Only include available entries",
        kind: ParamKind::Boolean,
        required: false,
        enum_values: &[],
        binding: CliBinding::BoolFlag("available"),
    },
];

const PARAMS_DEVICES: &[ParamSpec] = &[ParamSpec {
    name: "available",
    description: "Only include available devices",
    kind: ParamKind::Boolean,
    required: false,
    enum_values: &[],
    binding: CliBinding::BoolFlag("available"),
}];

const PARAMS_CREATE: &[ParamSpec] = &[
    ParamSpec {
        name: "no_template",
        description: "Skip cloning any pre-captured golden standby template (--no-template)",
        kind: ParamKind::Boolean,
        required: false,
        enum_values: &[],
        binding: CliBinding::BoolFlag("--no-template"),
    },
    ParamSpec {
        name: "locale",
        description: "Initial locale identifier, such as fr-CA",
        kind: ParamKind::String,
        required: false,
        enum_values: &[],
        binding: CliBinding::ValueFlag("--locale"),
    },
    ParamSpec {
        name: "name",
        description: "Display name for the new simulator device",
        kind: ParamKind::String,
        required: true,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
    ParamSpec {
        name: "device_type",
        description: "SimDeviceType identifier or device type name",
        kind: ParamKind::String,
        required: true,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
    ParamSpec {
        name: "runtime",
        description: "Optional runtime identifier, version, or build string",
        kind: ParamKind::String,
        required: false,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
];

const PARAMS_CLONE: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "new_name",
        description: "Display name for the cloned simulator device",
        kind: ParamKind::String,
        required: true,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
];

const PARAMS_RENAME: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "name",
        description: "New display name of the simulator device",
        kind: ParamKind::String,
        required: true,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
];

const PARAMS_UPGRADE: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "runtime",
        description: "Identifier or version of an installed runtime that is not older",
        kind: ParamKind::String,
        required: true,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
];

const PARAMS_NOTIFY: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "name",
        description: "Name of the Darwin notification",
        kind: ParamKind::String,
        required: true,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
];

const PARAMS_APP_DATA: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "path",
        description: "Path of the .xcappdata package",
        kind: ParamKind::String,
        required: true,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
];

const PARAMS_LOGVERBOSE: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "mode",
        description: "Whether to keep debug messages",
        kind: ParamKind::String,
        required: true,
        enum_values: &["enable", "disable"],
        binding: CliBinding::Positional,
    },
];

const PARAMS_DIAGNOSE: &[ParamSpec] = &[
    ParamSpec {
        name: "output",
        description: "Folder for the archive, or the path of the archive itself (default /tmp)",
        kind: ParamKind::String,
        required: false,
        enum_values: &[],
        binding: CliBinding::ValueFlag("--output"),
    },
    ParamSpec {
        name: "device",
        description: "Only this simulator. Default: the booted ones, or all when none is booted",
        kind: ParamKind::String,
        required: false,
        enum_values: &[],
        binding: CliBinding::ValueFlag("--udid"),
    },
    ParamSpec {
        name: "all_logs",
        description: "Also simulators that are not booted",
        kind: ParamKind::Boolean,
        required: false,
        enum_values: &[],
        binding: CliBinding::BoolFlag("--all-logs"),
    },
    ParamSpec {
        name: "data_container",
        description: "Also the files of the simulator and its apps, which can be private and large",
        kind: ParamKind::Boolean,
        required: false,
        enum_values: &[],
        binding: CliBinding::BoolFlag("--data-container"),
    },
    ParamSpec {
        name: "no_archive",
        description: "Leave a folder instead of an archive",
        kind: ParamKind::Boolean,
        required: false,
        enum_values: &[],
        binding: CliBinding::BoolFlag("--no-archive"),
    },
];

const PARAMS_BOOT: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "fresh",
        description: "Discard warm standby/snapshot state and perform a cold boot",
        kind: ParamKind::Boolean,
        required: false,
        enum_values: &[],
        binding: CliBinding::BoolFlag("--fresh"),
    },
];

const PARAMS_SHUTDOWN: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "standby",
        description: "Leave warm standby snapshot metadata intact (--standby)",
        kind: ParamKind::Boolean,
        required: false,
        enum_values: &[],
        binding: CliBinding::BoolFlag("--standby"),
    },
];

const PARAMS_PRESET: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "preset",
        description: "Environment preset (defaults to ci-default)",
        kind: ParamKind::String,
        required: false,
        enum_values: &["ci-default", "ci-clean", "dark-ci"],
        binding: CliBinding::Positional,
    },
    P_ARGS_OPT,
];

const PARAMS_SNAPSHOT: &[ParamSpec] = &[
    ParamSpec {
        name: "action",
        description: "Snapshot subcommand",
        kind: ParamKind::String,
        required: true,
        enum_values: &["save", "restore", "list", "delete"],
        binding: CliBinding::Positional,
    },
    P_ARGS_OPT,
];

const PARAMS_TEMPLATE: &[ParamSpec] = &[
    ParamSpec {
        name: "action",
        description: "Template subcommand (capture, list, delete)",
        kind: ParamKind::String,
        required: true,
        enum_values: &["capture", "list", "delete"],
        binding: CliBinding::Positional,
    },
    P_ARGS_OPT,
];

const PARAMS_RUNTIME: &[ParamSpec] = &[
    ParamSpec {
        name: "action",
        description: "Runtime subcommand (list, add, delete)",
        kind: ParamKind::String,
        required: true,
        enum_values: &["list", "add", "delete", "verify", "match"],
        binding: CliBinding::Positional,
    },
    P_ARGS_OPT,
];

const PARAMS_BOOTSTATUS: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "boot_if_needed",
        description: "Boot device if not already booted (-b)",
        kind: ParamKind::Boolean,
        required: false,
        enum_values: &[],
        binding: CliBinding::BoolFlag("-b"),
    },
];

const PARAMS_PAIR: &[ParamSpec] = &[
    ParamSpec {
        name: "watch_device",
        description: "Apple Watch device UDID or name",
        kind: ParamKind::String,
        required: true,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
    ParamSpec {
        name: "phone_device",
        description: "Companion iPhone device UDID or name",
        kind: ParamKind::String,
        required: true,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
];

const PARAMS_PBSYNC: &[ParamSpec] = &[
    ParamSpec {
        name: "source",
        description: "Device UDID or name whose clipboard is read",
        kind: ParamKind::String,
        required: true,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
    ParamSpec {
        name: "destination",
        description: "Device UDID or name whose clipboard gets the text",
        kind: ParamKind::String,
        required: true,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
];

const PARAMS_PAIR_SEL: &[ParamSpec] = &[ParamSpec {
    name: "pair",
    description: "Device pair UDID",
    kind: ParamKind::String,
    required: true,
    enum_values: &[],
    binding: CliBinding::Positional,
}];

const PARAMS_KEYCHAIN: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "action",
        description: "Keychain action",
        kind: ParamKind::String,
        required: true,
        enum_values: &["add-root-cert", "add-cert", "reset"],
        binding: CliBinding::Positional,
    },
    ParamSpec {
        name: "path",
        description: "Host PEM/DER certificate file path",
        kind: ParamKind::String,
        required: false,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
    ParamSpec {
        name: "pem",
        description: "Inline PEM certificate text (passed via stdin when path is omitted)",
        kind: ParamKind::String,
        required: false,
        enum_values: &[],
        binding: CliBinding::StdinRaw { push_dash: true },
    },
];

const PARAMS_INSTALL: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "path",
        description: "Host path to an .app, .ipa, .zip or single-app .xcarchive, or HTTPS IPA URL",
        kind: ParamKind::String,
        required: true,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
];

const PARAMS_BUNDLE: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "bundle_id",
        description: "Application CFBundleIdentifier",
        kind: ParamKind::String,
        required: true,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
];

const PARAMS_LAUNCH: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "bundle_id",
        description: "Application CFBundleIdentifier",
        kind: ParamKind::String,
        required: true,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
    P_ARGS_OPT,
];

const PARAMS_SPAWN: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "path",
        description: "Executable path inside simulator runtime/container",
        kind: ParamKind::String,
        required: true,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
    P_ARGS_OPT,
];

const PARAMS_GET_CONTAINER: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "bundle_id",
        description: "Application CFBundleIdentifier",
        kind: ParamKind::String,
        required: true,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
    ParamSpec {
        name: "container",
        description: "app, data, groups, or the identifier of one app group",
        kind: ParamKind::String,
        required: false,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
];

const PARAMS_GETENV: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "variable",
        description: "Environment variable name",
        kind: ParamKind::String,
        required: true,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
];

const PARAMS_DIFF: &[ParamSpec] = &[
    ParamSpec {
        name: "before",
        description: "Baseline PNG",
        kind: ParamKind::String,
        required: true,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
    ParamSpec {
        name: "after",
        description: "Candidate PNG",
        kind: ParamKind::String,
        required: true,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
    ParamSpec {
        name: "out",
        description: "Highlighted PNG path",
        kind: ParamKind::String,
        required: false,
        enum_values: &[],
        binding: CliBinding::ValueFlag("--out"),
    },
    ParamSpec {
        name: "threshold",
        description: "Allowed percentage of changed pixels (0 to 100)",
        kind: ParamKind::Number,
        required: false,
        enum_values: &[],
        binding: CliBinding::ValueFlag("--threshold"),
    },
];

const PARAMS_IO: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "operation",
        description: "Media I/O operation (screenshot or recordVideo)",
        kind: ParamKind::String,
        required: true,
        enum_values: &["screenshot", "recordVideo"],
        binding: CliBinding::Positional,
    },
    P_ARGS_OPT,
];

const PARAMS_OPENURL: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "url",
        description: "URL or deep-link URI to open",
        kind: ParamKind::String,
        required: true,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
];

const PARAMS_PBCOPY: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "text",
        description: "UTF-8 text to place on the simulator pasteboard",
        kind: ParamKind::String,
        required: true,
        enum_values: &[],
        binding: CliBinding::StdinRaw { push_dash: false },
    },
];

const PARAMS_DEVICE_ONLY: &[ParamSpec] = &[P_DEVICE_REQ];
const PARAMS_TARGET_ONLY: &[ParamSpec] = &[P_TARGET_REQ];

const PARAMS_UI: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "operation",
        description: "UI setting to query or change, or event to send",
        kind: ParamKind::String,
        required: true,
        enum_values: &[
            "appearance",
            "orientation",
            "content_size",
            "increase_contrast",
            "keyboard",
            "locale",
            "memory_warning",
            "shake",
            "button",
            "gesture",
            "text",
        ],
        binding: CliBinding::Positional,
    },
    P_ARGS_OPT,
];

const PARAMS_BIOMETRIC: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "operation",
        description: "Biometric enrollment, status, or authentication event",
        kind: ParamKind::String,
        required: true,
        enum_values: &["enroll", "unenroll", "status", "match", "nonmatch"],
        binding: CliBinding::Positional,
    },
    ParamSpec {
        name: "type",
        description: "Biometric sensor (defaults to auto)",
        kind: ParamKind::String,
        required: false,
        enum_values: &["face", "touch", "auto"],
        binding: CliBinding::ValueFlag("--type"),
    },
];

const PARAMS_STATUS_BAR: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "operation",
        description: "Status bar action (list, clear or override)",
        kind: ParamKind::String,
        required: true,
        enum_values: &["list", "clear", "override"],
        binding: CliBinding::Positional,
    },
    P_ARGS_OPT,
];

const PARAMS_LOCATION: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "operation",
        description: "Location simulation action (list, clear, set, run, or start)",
        kind: ParamKind::String,
        required: true,
        enum_values: &["list", "clear", "set", "run", "start"],
        binding: CliBinding::Positional,
    },
    P_ARGS_OPT,
];

const PARAMS_PRIVACY: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "action",
        description: "Privacy permission action (grant, revoke, or reset)",
        kind: ParamKind::String,
        required: true,
        enum_values: &["grant", "revoke", "reset"],
        binding: CliBinding::Positional,
    },
    P_ARGS_OPT,
];

const PARAMS_LOG: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "action",
        description: "Log query action (show or stream)",
        kind: ParamKind::String,
        required: true,
        enum_values: &["show", "stream"],
        binding: CliBinding::Positional,
    },
    P_ARGS_OPT,
];

const PARAMS_PUSH: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "bundle_id",
        description: "Target application bundle identifier",
        kind: ParamKind::String,
        required: true,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
    ParamSpec {
        name: "path",
        description: "Path to APNs JSON payload file",
        kind: ParamKind::String,
        required: false,
        enum_values: &[],
        binding: CliBinding::Positional,
    },
    ParamSpec {
        name: "payload",
        description: "Inline JSON APNs payload object or string",
        kind: ParamKind::JsonOrString,
        required: false,
        enum_values: &[],
        binding: CliBinding::StdinJsonOrDash,
    },
];

const PARAMS_ADDMEDIA: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "paths",
        description: "Media file paths (PNG/JPEG/MP4/MOV) to import",
        kind: ParamKind::StringList,
        required: true,
        enum_values: &[],
        binding: CliBinding::Variadic,
    },
];

const PARAMS_XCTEST: &[ParamSpec] = &[
    ParamSpec {
        name: "action",
        description: "XCTest harness action (parse, shard, coverage, merge-lcov, report, run)",
        kind: ParamKind::String,
        required: true,
        enum_values: &["parse", "shard", "coverage", "merge-lcov", "report", "run"],
        binding: CliBinding::Positional,
    },
    P_ARGS_OPT,
];

const PARAMS_A11Y: &[ParamSpec] = &[
    ParamSpec {
        name: "action",
        description: "Accessibility inspection/OCR action (snapshot, diff, audit, ocr, tap, wait)",
        kind: ParamKind::String,
        required: true,
        enum_values: &["snapshot", "diff", "audit", "ocr", "tap", "wait"],
        binding: CliBinding::Positional,
    },
    P_ARGS_OPT,
];

const PARAMS_WEB_INSPECTOR: &[ParamSpec] = &[
    P_DEVICE_REQ,
    ParamSpec {
        name: "action",
        description: "Web Inspector command (targets, eval, dom, navigate, console)",
        kind: ParamKind::String,
        required: true,
        enum_values: &["targets", "eval", "dom", "navigate", "console"],
        binding: CliBinding::Positional,
    },
    P_ARGS_OPT,
];

const PARAMS_PROFILE: &[ParamSpec] = &[
    ParamSpec {
        name: "action",
        description: "CPU profiler action (record, fold, flamegraph, inspect)",
        kind: ParamKind::String,
        required: true,
        enum_values: &["record", "fold", "flamegraph", "inspect"],
        binding: CliBinding::Positional,
    },
    P_ARGS_OPT,
];

const PARAMS_NET: &[ParamSpec] = &[
    ParamSpec {
        name: "action",
        description: "Zero-proxy net action (rule-add, rule-list, rule-clear, capture, export-har, simulate)",
        kind: ParamKind::String,
        required: true,
        enum_values: &[
            "rule-add",
            "rule-list",
            "rule-clear",
            "capture",
            "export-har",
            "simulate",
        ],
        binding: CliBinding::Positional,
    },
    P_ARGS_OPT,
];

const PARAMS_DEBUGSERVER: &[ParamSpec] = &[
    ParamSpec {
        name: "action",
        description: "LLDB/GDB RSP debugserver action (probe, lldb-config, serve)",
        kind: ParamKind::String,
        required: true,
        enum_values: &["probe", "lldb-config", "serve"],
        binding: CliBinding::Positional,
    },
    P_ARGS_OPT,
];

/// Single unified table of `simctl` commands, `xtoolbox`-compatible RPC methods, and MCP tools.
pub const COMMAND_TABLE: &[CommandSpec] = &[
    CommandSpec {
        cli_verb: "list",
        rpc_method: "sim.list",
        mcp_name: "sim_list",
        category: "inventory",
        summary: "List available device types, runtimes, devices, and device pairs",
        usage: "list [-j|--json] [--json-output=<path>] [--json-fd=<fd>] [-v] [devicetypes|runtimes|devices|pairs] [<search term>|available]",
        fixed_prefix: &["list"],
        fixed_suffix: &["--json"],
        is_primary_cli: true,
        reads_stdin: false,
        safety: READ_ONLY,
        params: PARAMS_LIST,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "list",
        rpc_method: "sim.devices",
        mcp_name: "sim_devices",
        category: "inventory",
        summary: "List simulator devices grouped by runtime (`xtoolbox serve` parity)",
        usage: "list devices [available] --json",
        fixed_prefix: &["list", "devices"],
        fixed_suffix: &["--json"],
        is_primary_cli: false,
        reads_stdin: false,
        safety: READ_ONLY,
        params: PARAMS_DEVICES,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "list",
        rpc_method: "sim.runtimes",
        mcp_name: "sim_runtimes",
        category: "inventory",
        summary: "List prepared simulator runtimes (`xtoolbox serve` parity)",
        usage: "list runtimes --json",
        fixed_prefix: &["list", "runtimes"],
        fixed_suffix: &["--json"],
        is_primary_cli: false,
        reads_stdin: false,
        safety: READ_ONLY,
        params: &[],
        result_key: None,
    },
    CommandSpec {
        cli_verb: "list",
        rpc_method: "sim.devicetypes",
        mcp_name: "sim_devicetypes",
        category: "inventory",
        summary: "List supported simulator device types",
        usage: "list devicetypes --json",
        fixed_prefix: &["list", "devicetypes"],
        fixed_suffix: &["--json"],
        is_primary_cli: false,
        reads_stdin: false,
        safety: READ_ONLY,
        params: &[],
        result_key: None,
    },
    CommandSpec {
        cli_verb: "list",
        rpc_method: "sim.pairs",
        mcp_name: "sim_pairs",
        category: "inventory",
        summary: "List Apple Watch / iPhone simulator pairs",
        usage: "list pairs --json",
        fixed_prefix: &["list", "pairs"],
        fixed_suffix: &["--json"],
        is_primary_cli: false,
        reads_stdin: false,
        safety: READ_ONLY,
        params: &[],
        result_key: None,
    },
    CommandSpec {
        cli_verb: "create",
        rpc_method: "sim.create",
        mcp_name: "sim_create",
        category: "lifecycle",
        summary: "Create a new simulator device",
        usage: "create [--no-template] [--locale <id>] <name> <device type id> [<runtime id>]",
        fixed_prefix: &["create"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: MUTATING,
        params: PARAMS_CREATE,
        result_key: Some("udid"),
    },
    CommandSpec {
        cli_verb: "clone",
        rpc_method: "sim.clone",
        mcp_name: "sim_clone",
        category: "lifecycle",
        summary: "Clone an existing shutdown simulator device",
        usage: "clone <device> <new name>",
        fixed_prefix: &["clone"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: MUTATING,
        params: PARAMS_CLONE,
        result_key: Some("udid"),
    },
    CommandSpec {
        cli_verb: "diagnose",
        rpc_method: "sim.diagnose",
        mcp_name: "sim_diagnose",
        category: "lifecycle",
        summary: "Collect the logs of simulators in an archive for a bug report",
        usage: "diagnose [-bX] [--timeout=<seconds>] [--no-archive] [--all-logs] [--data-container] [--output=<path>] [--udid=<device>]",
        fixed_prefix: &["diagnose"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: IDEMPOTENT_MUT,
        params: PARAMS_DIAGNOSE,
        result_key: Some("path"),
    },
    CommandSpec {
        cli_verb: "rename",
        rpc_method: "sim.rename",
        mcp_name: "sim_rename",
        category: "lifecycle",
        summary: "Rename a simulator device",
        usage: "rename <device> <name>",
        fixed_prefix: &["rename"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: IDEMPOTENT_MUT,
        params: PARAMS_RENAME,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "delete",
        rpc_method: "sim.delete",
        mcp_name: "sim_delete",
        category: "lifecycle",
        summary: "Delete a simulator device, all devices, or unavailable devices",
        usage: "delete <device> [<device>...] | unavailable | all",
        fixed_prefix: &["delete"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: DESTRUCTIVE,
        params: PARAMS_TARGET_ONLY,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "erase",
        rpc_method: "sim.erase",
        mcp_name: "sim_erase",
        category: "lifecycle",
        summary: "Erase a simulator device's contents and settings",
        usage: "erase <device>...|all",
        fixed_prefix: &["erase"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: DESTRUCTIVE,
        params: PARAMS_TARGET_ONLY,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "boot",
        rpc_method: "sim.boot",
        mcp_name: "sim_boot",
        category: "lifecycle",
        summary: "Boot a simulator device",
        usage: "boot <device> [--arch=<type>] [--fresh]",
        fixed_prefix: &["boot"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: IDEMPOTENT_MUT,
        params: PARAMS_BOOT,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "standby",
        rpc_method: "sim.standby",
        mcp_name: "sim_standby",
        category: "lifecycle",
        summary: "Freeze a booted device into warm standby",
        usage: "standby <device>",
        fixed_prefix: &["standby"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: IDEMPOTENT_MUT,
        params: PARAMS_DEVICE_ONLY,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "prewarm",
        rpc_method: "sim.prewarm",
        mcp_name: "sim_prewarm",
        category: "lifecycle",
        summary: "Boot and freeze a device directly into warm standby",
        usage: "prewarm <device>",
        fixed_prefix: &["prewarm"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: MUTATING,
        params: PARAMS_DEVICE_ONLY,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "preset",
        rpc_method: "sim.preset",
        mcp_name: "sim_preset",
        category: "device_io",
        summary: "Apply deterministic settings and optionally reset keychain and privacy",
        usage: "preset [apply] <device> [ci-default|ci-clean|dark-ci] [--locale <id>] [--timezone <iana>] [--appearance light|dark] [--content-size <category>] [--status-bar-time <HH:MM>] [--no-status-bar] [--location <lat,lon>|clear] [--grant <service:bundle_id>] [--reset-privacy <service>] [--reset-keychain|--no-reset-keychain] [--json|-j]",
        fixed_prefix: &["preset"],
        fixed_suffix: &["--json"],
        is_primary_cli: true,
        reads_stdin: false,
        safety: DESTRUCTIVE,
        params: PARAMS_PRESET,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "snapshot",
        rpc_method: "sim.snapshot",
        mcp_name: "sim_snapshot",
        category: "lifecycle",
        summary: "Save or restore shutdown device data including installed apps",
        usage: "snapshot <save <device> <name> [--force]|restore <device> <name>|list|delete <name>> [--json|-j]",
        fixed_prefix: &["snapshot"],
        fixed_suffix: &["--json"],
        is_primary_cli: true,
        reads_stdin: false,
        safety: DESTRUCTIVE,
        params: PARAMS_SNAPSHOT,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "template",
        rpc_method: "sim.template",
        mcp_name: "sim_template",
        category: "lifecycle",
        summary: "Manage fast-boot simulator device templates",
        usage: "template <capture <device>|list [--json]|delete <target>>",
        fixed_prefix: &["template"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: MUTATING,
        params: PARAMS_TEMPLATE,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "runtime",
        rpc_method: "sim.runtime",
        mcp_name: "sim_runtime",
        category: "lifecycle",
        summary: "List, stage or prepare, and delete iOS simulator runtimes",
        usage: "runtime <list [available] [-j|--json] [--json-output=<path>] [--json-fd=<fd>]|match list [-j|--json]|add <path> [--coresim-root <path>] [--catalog-dir <dir>] [--dyld-cache-dir <dir>]|verify <id>|delete [-n|--dry-run] [-k|--keep-asset] <id|version|all|-d <days>|--notUsedSinceDays <days>>>",
        fixed_prefix: &["runtime"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: MUTATING,
        params: PARAMS_RUNTIME,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "shutdown",
        rpc_method: "sim.shutdown",
        mcp_name: "sim_shutdown",
        category: "lifecycle",
        summary: "Shutdown a simulator device or enter standby",
        usage: "shutdown <device>...|all [--standby]",
        fixed_prefix: &["shutdown"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: IDEMPOTENT_MUT,
        params: PARAMS_SHUTDOWN,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "bootstatus",
        rpc_method: "sim.bootstatus",
        mcp_name: "sim_bootstatus",
        category: "lifecycle",
        summary: "Report or wait for simulator boot status",
        usage: "bootstatus <device> [-b]",
        fixed_prefix: &["bootstatus"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: READ_ONLY,
        params: PARAMS_BOOTSTATUS,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "pair",
        rpc_method: "sim.pair",
        mcp_name: "sim_pair",
        category: "pairing",
        summary: "Create an active Apple Watch / iPhone device pair",
        usage: "pair <watch device> <phone device>",
        fixed_prefix: &["pair"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: MUTATING,
        params: PARAMS_PAIR,
        result_key: Some("pair_udid"),
    },
    CommandSpec {
        cli_verb: "unpair",
        rpc_method: "sim.unpair",
        mcp_name: "sim_unpair",
        category: "pairing",
        summary: "Remove an existing Watch / iPhone device pair",
        usage: "unpair <pair udid>",
        fixed_prefix: &["unpair"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: DESTRUCTIVE,
        params: PARAMS_PAIR_SEL,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "pair_activate",
        rpc_method: "sim.pair_activate",
        mcp_name: "sim_pair_activate",
        category: "pairing",
        summary: "Activate a Watch / iPhone device pair",
        usage: "pair_activate <pair udid>",
        fixed_prefix: &["pair_activate"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: IDEMPOTENT_MUT,
        params: PARAMS_PAIR_SEL,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "keychain",
        rpc_method: "sim.keychain",
        mcp_name: "sim_keychain",
        category: "security",
        summary: "Add root/leaf certificates or reset device keychain",
        usage: "keychain <device> <add-root-cert <path>|add-cert <path>|reset>",
        fixed_prefix: &["keychain"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: true,
        safety: MUTATING,
        params: PARAMS_KEYCHAIN,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "install",
        rpc_method: "sim.install",
        mcp_name: "sim_install",
        category: "apps",
        summary: "Install an app bundle, archive or remote IPA onto a simulator device",
        usage: "install <device> <path-or-URL>",
        fixed_prefix: &["install"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: MUTATING,
        params: PARAMS_INSTALL,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "uninstall",
        rpc_method: "sim.uninstall",
        mcp_name: "sim_uninstall",
        category: "apps",
        summary: "Uninstall an app bundle from a simulator device",
        usage: "uninstall <device> <bundle identifier>",
        fixed_prefix: &["uninstall"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: DESTRUCTIVE,
        params: PARAMS_BUNDLE,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "launch",
        rpc_method: "sim.launch",
        mcp_name: "sim_launch",
        category: "apps",
        summary: "Launch an installed app by bundle identifier",
        usage: "launch [--wait-for-debugger] [--console|--console-pty] [--stdout=<path>] [--stderr=<path>] [--terminate-running-process] [--arch=<arch>] <device> <bundle identifier> [args...]",
        fixed_prefix: &["launch"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: MUTATING,
        params: PARAMS_LAUNCH,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "spawn",
        rpc_method: "sim.spawn",
        mcp_name: "sim_spawn",
        category: "apps",
        summary: "Spawn a process inside the simulator environment",
        usage: "spawn [-w|--wait-for-debugger] [-s|--standalone] [-a <arch>|--arch=<arch>] <device> <executable> [args...]",
        fixed_prefix: &["spawn"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: MUTATING,
        params: PARAMS_SPAWN,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "terminate",
        rpc_method: "sim.terminate",
        mcp_name: "sim_terminate",
        category: "apps",
        summary: "Terminate a running app by bundle identifier",
        usage: "terminate <device> <bundle identifier>",
        fixed_prefix: &["terminate"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: IDEMPOTENT_MUT,
        params: PARAMS_BUNDLE,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "get_app_container",
        rpc_method: "sim.get_app_container",
        mcp_name: "sim_get_app_container",
        category: "apps",
        summary: "Print the path of an installed app, its data or its app groups",
        usage: "get_app_container <device> <bundle identifier> [app|data|groups|<group identifier>]",
        fixed_prefix: &["get_app_container"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: READ_ONLY,
        params: PARAMS_GET_CONTAINER,
        result_key: Some("path"),
    },
    CommandSpec {
        cli_verb: "listapps",
        rpc_method: "sim.listapps",
        mcp_name: "sim_listapps",
        category: "apps",
        summary: "List installed applications on a booted simulator",
        usage: "listapps <device> [--json]",
        fixed_prefix: &["listapps"],
        fixed_suffix: &["--json"],
        is_primary_cli: true,
        reads_stdin: false,
        safety: READ_ONLY,
        params: PARAMS_DEVICE_ONLY,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "appinfo",
        rpc_method: "sim.appinfo",
        mcp_name: "sim_appinfo",
        category: "apps",
        summary: "Show information about an installed application on a booted simulator",
        usage: "appinfo <device> <app bundle identifier>",
        fixed_prefix: &["appinfo"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: READ_ONLY,
        params: PARAMS_BUNDLE,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "upgrade",
        rpc_method: "sim.upgrade",
        mcp_name: "sim_upgrade",
        category: "lifecycle",
        summary: "Give a stopped simulator a newer runtime",
        usage: "upgrade <device> <runtime id>",
        fixed_prefix: &["upgrade"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: IDEMPOTENT_MUT,
        params: PARAMS_UPGRADE,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "notify_post",
        rpc_method: "sim.notify_post",
        mcp_name: "sim_notify_post",
        category: "system",
        summary: "Post a Darwin notification on a booted simulator",
        usage: "notify_post <device> <name>",
        fixed_prefix: &["notify_post"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: MUTATING,
        params: PARAMS_NOTIFY,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "icloud_sync",
        rpc_method: "sim.icloud_sync",
        mcp_name: "sim_icloud_sync",
        category: "system",
        summary: "Ask iCloud to sync. It fails, because a simulator has no iCloud account",
        usage: "icloud_sync <device>",
        fixed_prefix: &["icloud_sync"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: MUTATING,
        params: PARAMS_DEVICE_ONLY,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "install_app_data",
        rpc_method: "sim.install_app_data",
        mcp_name: "sim_install_app_data",
        category: "apps",
        summary: "Replace the data of an app with an .xcappdata package, and end the app",
        usage: "install_app_data <device> <path to xcappdata package>",
        fixed_prefix: &["install_app_data"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: DESTRUCTIVE,
        params: PARAMS_APP_DATA,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "logverbose",
        rpc_method: "sim.logverbose",
        mcp_name: "sim_logverbose",
        category: "system",
        summary: "Keep debug messages in the system log, from the next start on",
        usage: "logverbose [<device>] <enable|disable>",
        fixed_prefix: &["logverbose"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: IDEMPOTENT_MUT,
        params: PARAMS_LOGVERBOSE,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "getenv",
        rpc_method: "sim.getenv",
        mcp_name: "sim_getenv",
        category: "apps",
        summary: "Print an environment variable from a booted simulator",
        usage: "getenv <device> <variable name>",
        fixed_prefix: &["getenv"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: READ_ONLY,
        params: PARAMS_GETENV,
        result_key: Some("value"),
    },
    CommandSpec {
        cli_verb: "io",
        rpc_method: "sim.io",
        mcp_name: "sim_io",
        category: "media",
        summary: "Capture screenshots, compare PNGs, record video or add Files documents",
        usage: "io <device> <enumerate|screenshot [--type=<png|tiff|bmp|gif|jpeg>] [--mask=<ignored|alpha|black>] <path>|recordVideo [-f] [--codec=<hevc|h264>] [--mask=<ignored|alpha|black>] [--duration=<seconds>] <path>> | io addfile <device> <path>... | io diff <before.png> <after.png> [--out <diff.png>] [--threshold <pct>] [--json]",
        fixed_prefix: &["io"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: MUTATING,
        params: PARAMS_IO,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "io",
        rpc_method: "sim.io.diff",
        mcp_name: "sim_io_diff",
        category: "media",
        summary: "Compare two PNG screenshots",
        usage: "io diff <before.png> <after.png> [--out <diff.png>] [--threshold <pct>] [--json]",
        fixed_prefix: &["io", "diff"],
        fixed_suffix: &["--json"],
        is_primary_cli: false,
        reads_stdin: false,
        safety: MUTATING,
        params: PARAMS_DIFF,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "io",
        rpc_method: "sim.io.addfile",
        mcp_name: "sim_io_addfile",
        category: "media",
        summary: "Import documents into On My iPhone in Files",
        usage: "io addfile <device> <path>...",
        fixed_prefix: &["io", "addfile"],
        fixed_suffix: &[],
        is_primary_cli: false,
        reads_stdin: false,
        safety: MUTATING,
        params: &[
            P_DEVICE_REQ,
            ParamSpec {
                name: "paths",
                description: "Host document paths",
                kind: ParamKind::StringList,
                required: true,
                enum_values: &[],
                binding: CliBinding::Variadic,
            },
        ],
        result_key: None,
    },
    CommandSpec {
        cli_verb: "openurl",
        rpc_method: "sim.openurl",
        mcp_name: "sim_openurl",
        category: "apps",
        summary: "Open a URL or custom scheme in a booted simulator",
        usage: "openurl <device> <url>",
        fixed_prefix: &["openurl"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: MUTATING,
        params: PARAMS_OPENURL,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "pbcopy",
        rpc_method: "sim.pbcopy",
        mcp_name: "sim_pbcopy",
        category: "device_io",
        summary: "Copy UTF-8 text into the simulator pasteboard",
        usage: "pbcopy <device>",
        fixed_prefix: &["pbcopy"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: true,
        safety: IDEMPOTENT_MUT,
        params: PARAMS_PBCOPY,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "pbpaste",
        rpc_method: "sim.pbpaste",
        mcp_name: "sim_pbpaste",
        category: "device_io",
        summary: "Read UTF-8 text from the simulator pasteboard",
        usage: "pbpaste <device>",
        fixed_prefix: &["pbpaste"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: READ_ONLY,
        params: PARAMS_DEVICE_ONLY,
        result_key: Some("text"),
    },
    CommandSpec {
        cli_verb: "pbsync",
        rpc_method: "sim.pbsync",
        mcp_name: "sim_pbsync",
        category: "device_io",
        summary: "Copy the clipboard text of one simulator to another",
        usage: "pbsync [-v] [-p] <source device | host> <destination device | host>",
        fixed_prefix: &["pbsync"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: IDEMPOTENT_MUT,
        params: PARAMS_PBSYNC,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "ui",
        rpc_method: "sim.ui",
        mcp_name: "sim_ui",
        category: "device_io",
        summary: "Manage UI settings or send hardware buttons, gestures, text, shakes and memory warnings",
        usage: "ui <device> <appearance [light|dark]|orientation <val>|content_size [<val>]|increase_contrast [enabled|disabled]|keyboard [get|show|hide|toggle]|locale [<id>]|memory_warning|shake|button <home|lock|volume-up|volume-down|ringer> [--hold-ms <ms>]|gesture <home|app-switcher|control-center|notification-center|back|swipe> [--from <x,y> --to <x,y> --duration-ms <ms> --hold-ms <ms> --normalized]|text <text> [--mode auto|hid|paste]>",
        fixed_prefix: &["ui"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: MUTATING,
        params: PARAMS_UI,
        result_key: Some("value"),
    },
    CommandSpec {
        cli_verb: "biometric",
        rpc_method: "sim.biometric",
        mcp_name: "sim_biometric",
        category: "device_io",
        summary: "Manage biometric enrollment and simulate authentication on a booted device",
        usage: "biometric <device> <enroll|unenroll|status|match|nonmatch> [--type <face|touch|auto>] [--json|-j]",
        fixed_prefix: &["biometric"],
        fixed_suffix: &["--json"],
        is_primary_cli: true,
        reads_stdin: false,
        safety: MUTATING,
        params: PARAMS_BIOMETRIC,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "status_bar",
        rpc_method: "sim.status_bar",
        mcp_name: "sim_status_bar",
        category: "device_io",
        summary: "Override or clear simulator status bar indicators",
        usage: "status_bar <device> <list|clear|override <flags...>>",
        fixed_prefix: &["status_bar"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: IDEMPOTENT_MUT,
        params: PARAMS_STATUS_BAR,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "location",
        rpc_method: "sim.location",
        mcp_name: "sim_location",
        category: "device_io",
        summary: "Clear or set the simulated location, or move it along a route",
        usage: "location <device> <list|clear|set <lat,lon>|run <scenario>|start [--rate <hz>|--interval <secs>] [--speed <mps>] [--distance <m>] <-|<lat,lon> <lat,lon>...>>",
        fixed_prefix: &["location"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: IDEMPOTENT_MUT,
        params: PARAMS_LOCATION,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "push",
        rpc_method: "sim.push",
        mcp_name: "sim_push",
        category: "device_io",
        summary: "Deliver a simulated APNs JSON notification",
        usage: "push <device> [<bundle identifier>] <payload path|->",
        fixed_prefix: &["push"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: true,
        safety: MUTATING,
        params: PARAMS_PUSH,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "privacy",
        rpc_method: "sim.privacy",
        mcp_name: "sim_privacy",
        category: "security",
        summary: "Grant, revoke, or reset TCC privacy permissions",
        usage: "privacy <device> <grant|revoke|reset> <service> [<bundle id>]",
        fixed_prefix: &["privacy"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: IDEMPOTENT_MUT,
        params: PARAMS_PRIVACY,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "addmedia",
        rpc_method: "sim.addmedia",
        mcp_name: "sim_addmedia",
        category: "media",
        summary: "Import photos or videos into the simulator photo library",
        usage: "addmedia <device> <path>...",
        fixed_prefix: &["addmedia"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: MUTATING,
        params: PARAMS_ADDMEDIA,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "log",
        rpc_method: "sim.log",
        mcp_name: "sim_log",
        category: "diagnostics",
        summary: "Read or stream unified simulator logs",
        usage: "log <device> <show|stream> [flags...]",
        fixed_prefix: &["log"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: READ_ONLY,
        params: PARAMS_LOG,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "xctest",
        rpc_method: "sim.xctest",
        mcp_name: "sim_xctest",
        category: "testing",
        summary: "Parse .xctestrun, shard test pools, run XCTest/XCUITest/Swift Testing, and export .xcresult/JUnit/LCOV",
        usage: "xctest <parse|shard|coverage|merge-lcov|report|run> [args...]",
        fixed_prefix: &["xctest"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: MUTATING,
        params: PARAMS_XCTEST,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "a11y",
        rpc_method: "sim.a11y",
        mcp_name: "sim_a11y",
        category: "device_io",
        summary: "Inspect live accessibility, diff, audit, run OCR, tap by label or ref, and wait for text",
        usage: "a11y <snapshot|diff|audit|ocr|tap|wait> [args...]\n  a11y tap <device> <@eN|x,y|--label text> [--from-snapshot path] [--snapshot [path]|--return-snapshot] [--json]\n  a11y wait <device> --text <substring> [--timeout secs] [--interval-ms ms] [--ocr] [--json]",
        fixed_prefix: &["a11y"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: MUTATING,
        params: PARAMS_A11Y,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "web_inspector",
        rpc_method: "sim.web_inspector",
        mcp_name: "sim_web_inspector",
        category: "debugging",
        summary: "Bridge to WebKit Remote Web Inspector targets, JS eval, DOM, and console",
        usage: "web_inspector <device> <targets|eval|dom|navigate|console> [args...]",
        fixed_prefix: &["web_inspector"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: MUTATING,
        params: PARAMS_WEB_INSPECTOR,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "profile",
        rpc_method: "sim.profile",
        mcp_name: "sim_profile",
        category: "debugging",
        summary: "Sample guest CPU stacks via perf_event_open, fold stacks, and render SVG flamegraphs",
        usage: "profile <record|fold|flamegraph|inspect> [args...]",
        fixed_prefix: &["profile"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: MUTATING,
        params: PARAMS_PROFILE,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "net",
        rpc_method: "sim.net",
        mcp_name: "sim_net",
        category: "debugging",
        summary: "Zero-proxy network capture ledger, HAR 1.2 export, and mock/fault-injection rules",
        usage: "net <rule-add|rule-list|rule-clear|capture|export-har|simulate> [args...]",
        fixed_prefix: &["net"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: MUTATING,
        params: PARAMS_NET,
        result_key: None,
    },
    CommandSpec {
        cli_verb: "debugserver",
        rpc_method: "sim.debugserver",
        mcp_name: "sim_debugserver",
        category: "debugging",
        summary: "Swift-aware GDB RSP stub and remote-ios LLDB attach configuration",
        usage: "debugserver <probe|lldb-config|serve> [args...]",
        fixed_prefix: &["debugserver"],
        fixed_suffix: &[],
        is_primary_cli: true,
        reads_stdin: false,
        safety: MUTATING,
        params: PARAMS_DEBUGSERVER,
        result_key: None,
    },
];

/// Look up a primary CLI entry by `simctl` subcommand verb.
#[must_use]
pub fn find_by_cli(verb: &str) -> Option<&'static CommandSpec> {
    COMMAND_TABLE
        .iter()
        .find(|spec| spec.is_primary_cli && spec.cli_verb == verb)
}

/// Look up a command definition by RPC method (`sim.boot`, `sim_boot`, or bare verb).
#[must_use]
pub fn find_by_rpc(method: &str) -> Option<&'static CommandSpec> {
    COMMAND_TABLE
        .iter()
        .find(|spec| spec.rpc_method == method || spec.mcp_name == method)
        .or_else(|| find_by_cli(method))
}

/// Look up a command definition by MCP tool name (`sim_boot`).
#[must_use]
pub fn find_by_mcp(name: &str) -> Option<&'static CommandSpec> {
    COMMAND_TABLE.iter().find(|spec| spec.mcp_name == name)
}

/// Generate a JSON Schema object (`inputSchema`) from a [`CommandSpec`].
#[must_use]
pub fn command_input_schema(spec: &CommandSpec) -> Value {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for param in spec.params {
        properties.insert(param.name.to_owned(), param_to_schema(param));
        if param.required {
            required.push(Value::String(param.name.to_owned()));
        }
    }
    json!({
        "type": "object",
        "properties": Value::Object(properties),
        "required": Value::Array(required),
        "additionalProperties": false
    })
}

/// Generate the full MCP `tools/list` payload from [`COMMAND_TABLE`].
#[must_use]
pub fn mcp_tools_list_json() -> Value {
    let tools: Vec<Value> = COMMAND_TABLE
        .iter()
        .map(|spec| {
            json!({
                "name": spec.mcp_name,
                "description": spec.summary,
                "inputSchema": command_input_schema(spec),
                "annotations": spec.safety.to_annotations_json(),
            })
        })
        .collect();
    json!({ "tools": tools })
}

/// Generate an `rpc.discover` capability & schema document from [`COMMAND_TABLE`].
#[must_use]
pub fn rpc_discover_json() -> Value {
    let methods: Vec<Value> = COMMAND_TABLE
        .iter()
        .map(|spec| {
            json!({
                "name": spec.rpc_method,
                "mcp_name": spec.mcp_name,
                "cli_verb": spec.cli_verb,
                "category": spec.category,
                "summary": spec.summary,
                "usage": spec.usage,
                "params_schema": command_input_schema(spec),
                "annotations": spec.safety.to_annotations_json(),
            })
        })
        .collect();
    json!({
        "protocol": 1,
        "server": "xsim-rpc",
        "methods": methods,
    })
}

/// Render human-readable `simctl help` listing directly from [`COMMAND_TABLE`].
#[must_use]
pub fn render_simctl_help() -> String {
    let mut out = String::from(
        "usage: simctl [--set <path>] [--profiles <path>] <subcommand> ...\n       simctl help [subcommand]\n\nA <device> is a UDID, a name, or \"booted\" for a running simulator.\n\nSubcommands:\n",
    );
    let table = COMMAND_TABLE.iter().filter(|spec| spec.is_primary_cli);
    let commands = table
        .map(|spec| (spec.cli_verb, spec.summary))
        .chain(CLI_ONLY.iter().map(|(verb, summary, _)| (*verb, *summary)));
    for (verb, summary) in commands {
        push_fmt(&mut out, format_args!("    {verb:<19}{summary}\n"));
    }
    out
}

/// Commands that need a terminal or do nothing useful here, with their summary and usage.
const CLI_ONLY: &[(&str, &str, &str)] = &[
    (
        "darwinup",
        "Refused: only Apple has folders that this can work with",
        "darwinup [-fnsv] <platform> <command> [<archive> ...]",
    ),
    (
        "monitor",
        "Print every simulator, then each change until Ctrl-C",
        "monitor",
    ),
];

/// The help of one command.
pub(crate) fn command_help(verb: &str) -> Option<String> {
    let cli_only = CLI_ONLY.iter().find(|(name, ..)| *name == verb);
    let (summary, usage) = cli_only
        .map(|(_, summary, usage)| (*summary, *usage))
        .or_else(|| find_by_cli(verb).map(|spec| (spec.summary, spec.usage)))?;
    Some(format!("{summary}.\nUsage: simctl {usage}\n"))
}

/// Convert typed JSON `params` into `simctl` CLI arguments and optional stdin payload.
///
/// # Errors
/// Returns [`RpcCallError`] when required parameters are missing, unknown keys are supplied,
/// or parameter types fail schema validation.
pub fn params_to_simctl_argv(
    spec: &CommandSpec,
    params: &Value,
) -> Result<(Vec<String>, Option<Vec<u8>>), RpcCallError> {
    let map = expect_object_params(params)?;
    reject_unknown_params(spec, map)?;
    let mut argv: Vec<String> = spec.fixed_prefix.iter().map(|s| (*s).to_owned()).collect();
    let mut stdin_bytes: Option<Vec<u8>> = None;
    for param in spec.params {
        apply_param_to_argv(param, map.get(param.name), &mut argv, &mut stdin_bytes)?;
    }
    argv.extend(spec.fixed_suffix.iter().map(|s| (*s).to_owned()));
    Ok((argv, stdin_bytes))
}

/// Validate `params` against `spec`, and return the command that they mean.
///
/// # Errors
/// Returns [`RpcCallError`] on invalid params or parse failures.
pub fn typed_command(
    spec: &CommandSpec,
    params: &Value,
) -> Result<(SimctlCommand, Option<Vec<u8>>), RpcCallError> {
    let (argv, stdin_bytes) = params_to_simctl_argv(spec, params)?;
    let command = parse_simctl_args(&argv).map_err(|err| RpcCallError {
        code: map_exit_to_rpc_code(EXIT_USAGE),
        exit_code: EXIT_USAGE,
        message: err.to_string(),
    })?;
    // The clipboard of the computer can hold a password. Only its user copies it, at the command line.
    if let SimctlCommand::PbSync {
        source,
        destination,
        ..
    } = &command
        && [source, destination].iter().any(|place| *place == HOST)
    {
        return Err(RpcCallError {
            code: map_exit_to_rpc_code(EXIT_USAGE),
            exit_code: EXIT_USAGE,
            message: "sim.pbsync works between two simulators only".to_owned(),
        });
    }
    Ok((command, stdin_bytes))
}

/// Validate `params` against `spec`, execute through [`execute_simctl`], and return typed JSON.
///
/// # Errors
/// Returns [`RpcCallError`] on invalid params, parse failures, or non-zero `simctl` exit status.
pub fn execute_typed_command(
    ctx: &SimctlContext,
    spec: &CommandSpec,
    params: &Value,
) -> Result<Value, RpcCallError> {
    let (parsed, stdin_override) = typed_command(spec, params)?;
    let owned_ctx = stdin_override.map(|bytes| SimctlContext {
        paths: ctx.paths.clone(),
        engine: ctx.engine,
        env_vars: ctx.env_vars.clone(),
        stdin_bytes: Some(bytes),
    });
    let effective_ctx = owned_ctx.as_ref().unwrap_or(ctx);
    let outcome = execute_simctl(&parsed, effective_ctx);
    outcome_to_rpc_result(spec, &outcome)
}

fn outcome_to_rpc_result(
    spec: &CommandSpec,
    outcome: &SimctlOutcome,
) -> Result<Value, RpcCallError> {
    let trimmed = outcome.stdout.trim();
    if spec.rpc_method == "sim.io.diff"
        && (outcome.exit_code == 0 || outcome.exit_code == 1)
        && outcome.stderr.trim().is_empty()
        && trimmed.starts_with('{')
        && let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(trimmed)
    {
        obj.insert("passed".to_owned(), Value::Bool(outcome.exit_code == 0));
        obj.insert("exit_code".to_owned(), json!(outcome.exit_code));
        return Ok(Value::Object(obj));
    }
    // An error whose code has a low byte of zero ends simctl with 0, as on a Mac. Here it stays an error.
    let failed = outcome.stderr.starts_with(crate::ns_error::HEADLINE);
    if outcome.exit_code != 0 || failed {
        let msg = outcome.stderr.trim();
        let message = if msg.is_empty() {
            format!(
                "simctl {} exited with status {}",
                spec.cli_verb, outcome.exit_code
            )
        } else {
            msg.to_owned()
        };
        return Err(RpcCallError {
            code: map_exit_to_rpc_code(outcome.exit_code),
            exit_code: outcome.exit_code,
            message,
        });
    }
    if spec.fixed_suffix.contains(&"--json")
        && (trimmed.starts_with('{') || trimmed.starts_with('['))
        && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
    {
        return Ok(parsed);
    }
    let mut obj = Map::new();
    obj.insert("ok".to_owned(), Value::Bool(true));
    obj.insert("exit_code".to_owned(), json!(outcome.exit_code));
    obj.insert("output".to_owned(), Value::String(trimmed.to_owned()));
    if !outcome.stderr.trim().is_empty() {
        obj.insert(
            "stderr".to_owned(),
            Value::String(outcome.stderr.trim().to_owned()),
        );
    }
    if let Some(key) = spec.result_key {
        let val = if trimmed.is_empty() {
            Value::Null
        } else {
            Value::String(trimmed.to_owned())
        };
        obj.insert(key.to_owned(), val);
    }
    Ok(Value::Object(obj))
}

const fn map_exit_to_rpc_code(exit_code: i32) -> i32 {
    match exit_code {
        EXIT_USAGE => -32602,
        EXIT_INVALID_DEVICE | EXIT_INVALID_STATE | EXIT_UNSUPPORTED => -32000 - exit_code,
        _ => -32000,
    }
}

fn param_to_schema(param: &ParamSpec) -> Value {
    let mut obj = Map::new();
    obj.insert(
        "description".to_owned(),
        Value::String(param.description.to_owned()),
    );
    match param.kind {
        ParamKind::String => {
            obj.insert("type".to_owned(), Value::String("string".to_owned()));
        }
        ParamKind::Boolean => {
            obj.insert("type".to_owned(), Value::String("boolean".to_owned()));
        }
        ParamKind::Number => {
            obj.insert("type".into(), json!("number"));
        }
        ParamKind::Integer => {
            obj.insert("type".to_owned(), Value::String("integer".to_owned()));
        }
        ParamKind::StringList => {
            obj.insert("type".to_owned(), Value::String("array".to_owned()));
            obj.insert("items".to_owned(), json!({ "type": "string" }));
        }
        ParamKind::JsonOrString => {
            obj.insert("type".to_owned(), json!(["object", "string"]));
        }
    }
    if !param.enum_values.is_empty() {
        let enums: Vec<Value> = param
            .enum_values
            .iter()
            .map(|v| Value::String((*v).to_owned()))
            .collect();
        obj.insert("enum".to_owned(), Value::Array(enums));
    }
    Value::Object(obj)
}

fn expect_object_params(params: &Value) -> Result<&Map<String, Value>, RpcCallError> {
    match params {
        Value::Null => {
            static EMPTY: std::sync::LazyLock<Map<String, Value>> =
                std::sync::LazyLock::new(Map::new);
            Ok(&EMPTY)
        }
        Value::Object(map) => Ok(map),
        _ => Err(RpcCallError {
            code: -32602,
            exit_code: EXIT_USAGE,
            message: "params must be a JSON object".to_owned(),
        }),
    }
}

fn reject_unknown_params(spec: &CommandSpec, map: &Map<String, Value>) -> Result<(), RpcCallError> {
    for key in map.keys() {
        if !spec.params.iter().any(|p| p.name == key) {
            return Err(RpcCallError {
                code: -32602,
                exit_code: EXIT_USAGE,
                message: format!("unknown parameter '{key}' for {}", spec.rpc_method),
            });
        }
    }
    Ok(())
}

fn apply_param_to_argv(
    param: &ParamSpec,
    raw: Option<&Value>,
    argv: &mut Vec<String>,
    stdin_bytes: &mut Option<Vec<u8>>,
) -> Result<(), RpcCallError> {
    let Some(val) = raw else {
        if param.required {
            return Err(RpcCallError {
                code: -32602,
                exit_code: EXIT_USAGE,
                message: format!("missing required parameter '{}'", param.name),
            });
        }
        return Ok(());
    };
    if val.is_null() && !param.required {
        return Ok(());
    }
    match param.binding {
        CliBinding::Positional => {
            let s = expect_string_param(param, val)?;
            argv.push(s);
        }
        CliBinding::BoolFlag(flag) => {
            let b = val
                .as_bool()
                .ok_or_else(|| type_err(param.name, "boolean"))?;
            if b {
                argv.push(flag.to_owned());
            }
        }
        CliBinding::ValueFlag(flag) => {
            let s = scalar_to_string(param, val)?;
            argv.push(flag.to_owned());
            argv.push(s);
        }
        CliBinding::Variadic => {
            let arr = val
                .as_array()
                .ok_or_else(|| type_err(param.name, "array"))?;
            for item in arr {
                let s = item
                    .as_str()
                    .ok_or_else(|| type_err(param.name, "string[]"))?;
                argv.push(s.to_owned());
            }
        }
        CliBinding::StdinRaw { push_dash } => {
            let s = val.as_str().ok_or_else(|| type_err(param.name, "string"))?;
            *stdin_bytes = Some(s.as_bytes().to_vec());
            if push_dash {
                argv.push("-".to_owned());
            }
        }
        CliBinding::StdinJsonOrDash => {
            let bytes = match val {
                Value::String(s) => s.as_bytes().to_vec(),
                Value::Object(_) | Value::Array(_) => serde_json::to_vec(val)
                    .map_err(|e| type_err(param.name, &format!("JSON ({e})")))?,
                _ => return Err(type_err(param.name, "object or string")),
            };
            *stdin_bytes = Some(bytes);
            argv.push("-".to_owned());
        }
    }
    Ok(())
}

fn expect_string_param(param: &ParamSpec, val: &Value) -> Result<String, RpcCallError> {
    let s = val.as_str().ok_or_else(|| type_err(param.name, "string"))?;
    if !param.enum_values.is_empty() && !param.enum_values.contains(&s) {
        return Err(RpcCallError {
            code: -32602,
            exit_code: EXIT_USAGE,
            message: format!(
                "invalid value '{s}' for '{}'; expected one of: {}",
                param.name,
                param.enum_values.join(", ")
            ),
        });
    }
    Ok(s.to_owned())
}

fn scalar_to_string(param: &ParamSpec, val: &Value) -> Result<String, RpcCallError> {
    match param.kind {
        ParamKind::Number => val
            .as_f64()
            .map(|n| n.to_string())
            .ok_or_else(|| type_err(param.name, "number")),
        ParamKind::Integer => val
            .as_i64()
            .map(|n| n.to_string())
            .ok_or_else(|| type_err(param.name, "integer")),
        _ => expect_string_param(param, val),
    }
}

fn type_err(name: &str, expected: &str) -> RpcCallError {
    RpcCallError {
        code: -32602,
        exit_code: EXIT_USAGE,
        message: format!("parameter '{name}' must be {expected}"),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn command_table_entries_are_unique_and_emit_valid_schemas() {
        let mut rpc_names = BTreeSet::new();
        let mut mcp_names = BTreeSet::new();
        let mut cli_verbs = BTreeSet::new();

        for spec in COMMAND_TABLE {
            assert_ne!(spec.rpc_method, "");
            assert!(
                rpc_names.insert(spec.rpc_method),
                "dup rpc: {}",
                spec.rpc_method
            );
            assert_ne!(spec.mcp_name, "");
            assert!(spec.mcp_name.len() <= 64);
            assert!(
                spec.mcp_name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
                "invalid mcp tool name {}",
                spec.mcp_name
            );
            assert!(
                mcp_names.insert(spec.mcp_name),
                "dup mcp: {}",
                spec.mcp_name
            );
            if spec.is_primary_cli {
                assert!(
                    cli_verbs.insert(spec.cli_verb),
                    "dup cli: {}",
                    spec.cli_verb
                );
            }
            let schema = command_input_schema(spec);
            assert_eq!(schema.get("type").and_then(Value::as_str), Some("object"));
            assert_eq!(
                schema.get("additionalProperties").and_then(Value::as_bool),
                Some(false)
            );
            let props = schema.get("properties").and_then(Value::as_object).unwrap();
            let req = schema.get("required").and_then(Value::as_array).unwrap();
            for item in req {
                let key = item.as_str().unwrap();
                assert!(props.contains_key(key), "missing required prop {key}");
            }
        }
        assert!(find_by_cli("clone").is_some());
        assert!(find_by_rpc("sim.boot").is_some());
        assert!(find_by_mcp("sim_devices").is_some());
    }

    #[test]
    fn params_to_argv_validates_types_enums_and_stdin_bindings() {
        let boot = find_by_rpc("sim.boot").unwrap();
        let (argv, stdin) =
            params_to_simctl_argv(boot, &json!({ "device": "booted", "fresh": true })).unwrap();
        assert_eq!(argv, vec!["boot", "booted", "--fresh"]);
        assert!(stdin.is_none());

        let unknown = params_to_simctl_argv(boot, &json!({ "device": "booted", "extra": 1 }));
        assert!(unknown.is_err());

        let missing = params_to_simctl_argv(boot, &json!({}));
        assert!(missing.is_err());

        let list = find_by_rpc("sim.list").unwrap();
        let bad_enum = params_to_simctl_argv(list, &json!({ "filter": "invalid" }));
        assert!(bad_enum.is_err());

        let kc = find_by_rpc("sim.keychain").unwrap();
        let (kc_argv, kc_stdin) = params_to_simctl_argv(
            kc,
            &json!({ "device": "booted", "action": "add-cert", "pem": "PEMDATA" }),
        )
        .unwrap();
        assert_eq!(kc_argv, vec!["keychain", "booted", "add-cert", "-"]);
        assert_eq!(kc_stdin.as_deref(), Some(b"PEMDATA".as_slice()));

        let pbcopy = find_by_rpc("sim.pbcopy").unwrap();
        let (pb_argv, pb_stdin) =
            params_to_simctl_argv(pbcopy, &json!({ "device": "booted", "text": "hi" })).unwrap();
        assert_eq!(pb_argv, vec!["pbcopy", "booted"]);
        assert_eq!(pb_stdin.as_deref(), Some(b"hi".as_slice()));

        let pbsync = find_by_rpc("sim.pbsync").unwrap();
        let sync = |source: &str, destination: &str| {
            typed_command(
                pbsync,
                &json!({ "source": source, "destination": destination }),
            )
        };
        assert!(sync("A", "B").is_ok());
        assert!(sync("host", "B").is_err());
        assert!(sync("A", "host").is_err());
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "isolated test directory")]
    fn rpc_sim_io_diff_preserves_json_report_across_threshold() {
        struct DirGuard(std::path::PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).ok();
            }
        }
        let dir = std::env::temp_dir().join(format!(
            "xsim-cmd-diff-{}",
            crate::store::generate_uuid_v4_upper().unwrap()
        ));
        std::fs::create_dir(&dir).unwrap();
        let _guard = DirGuard(dir.clone());
        let ctx = SimctlContext {
            paths: xsim_core::env::XsimPaths {
                apple_store: dir.join("apple"),
                runtimes_dir: dir.join("runtimes"),
                state_dir: dir.join("state"),
            },
            engine: xsim_runtime::ContainerEngine::Podman,
            env_vars: std::collections::BTreeMap::new(),
            stdin_bytes: None,
        };
        let write_png = |name: &str, rgb: [u8; 4]| {
            let path = dir.join(name);
            let mut file = std::fs::File::create(&path).unwrap();
            let mut enc = png::Encoder::new(&mut file, 2, 1);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header()
                .unwrap()
                .write_image_data(&[rgb[0], rgb[1], rgb[2], rgb[3], 0, 0, 0, 255])
                .unwrap();
            path
        };
        let a = write_png("a.png", [0, 0, 0, 255]);
        let b = write_png("b.png", [10, 0, 0, 255]);
        let spec = find_by_rpc("sim.io.diff").unwrap();

        let matched =
            execute_typed_command(&ctx, spec, &json!({ "before": a, "after": a })).unwrap();
        assert_eq!(matched["passed"], true);
        assert_eq!(matched["exit_code"], 0);
        assert_eq!(matched["changed_pixels"], 0);

        let mismatched =
            execute_typed_command(&ctx, spec, &json!({ "before": a, "after": b })).unwrap();
        assert_eq!(mismatched["passed"], false);
        assert_eq!(mismatched["exit_code"], 1);
        assert_eq!(mismatched["changed_pixels"], 1);
    }

    #[test]
    fn every_command_table_entry_and_enum_option_parses_via_simctl_parser() {
        for spec in COMMAND_TABLE {
            let samples = sample_param_objects_for_spec(spec);
            assert!(
                !samples.is_empty(),
                "expected sample params for {}",
                spec.rpc_method
            );
            for params in samples {
                let (argv, _stdin) = params_to_simctl_argv(spec, &params).unwrap_or_else(|e| {
                    panic!(
                        "params_to_simctl_argv failed for {} ({params}): {}",
                        spec.rpc_method, e.message
                    )
                });
                let parsed = parse_simctl_args(&argv);
                let method = spec.rpc_method;
                assert!(
                    parsed.is_ok(),
                    "parse_simctl_args rejected {method} argv {argv:?}: {parsed:?}",
                );
            }
        }
    }

    fn sample_param_objects_for_spec(spec: &CommandSpec) -> Vec<Value> {
        match spec.rpc_method {
            "sim.list" => vec![
                json!({}),
                json!({"filter": "devices", "available": true}),
                json!({"filter": "devicetypes"}),
                json!({"filter": "runtimes"}),
                json!({"filter": "pairs"}),
            ],
            "sim.devices" => vec![json!({}), json!({"available": true})],
            "sim.create" => vec![
                json!({"name": "P", "device_type": "iPhone-16", "runtime": "iOS-26-5", "no_template": true, "locale": "fr-CA"}),
            ],
            "sim.preset" => {
                vec![json!({"device":"booted","preset":"dark-ci","args":["--locale","fr_CA"]})]
            }
            "sim.snapshot" => vec![
                json!({"action":"save","args":["Phone","clean","--force"]}),
                json!({"action":"list"}),
            ],
            "sim.template" => vec![
                json!({"action": "capture", "args": ["booted"]}),
                json!({"action": "list", "args": ["--json"]}),
                json!({"action": "delete", "args": ["tpl1"]}),
            ],
            "sim.runtime" => vec![
                json!({"action": "list", "args": ["--json"]}),
                json!({"action": "add", "args": ["/tmp/iOS_26.5.dmg", "--coresim-root", "/tmp/coresim", "--catalog-dir", "/tmp/catalog"]}),
                json!({"action": "delete", "args": ["26.5"]}),
            ],
            "sim.shutdown" => vec![
                json!({"device": "booted"}),
                json!({"device": "booted", "standby": true}),
            ],
            "sim.bootstatus" => vec![json!({"device": "booted", "boot_if_needed": true})],
            "sim.keychain" => vec![
                json!({"device": "booted", "action": "add-root-cert", "path": "/tmp/a.pem"}),
                json!({"device": "booted", "action": "add-cert", "pem": "PEM"}),
                json!({"device": "booted", "action": "reset"}),
            ],
            "sim.get_app_container" => vec![
                json!({"device": "booted", "bundle_id": "com.x.app", "container": "app"}),
                json!({"device": "booted", "bundle_id": "com.x.app", "container": "data"}),
                json!({"device": "booted", "bundle_id": "com.x.app", "container": "group.com.x"}),
            ],
            "sim.io" => vec![
                json!({"device": "booted", "operation": "screenshot", "args": ["/tmp/s.png"]}),
                json!({"device": "booted", "operation": "recordVideo", "args": ["--force", "/tmp/v.mp4"]}),
            ],
            "sim.ui" => vec![
                json!({"device": "booted", "operation": "appearance", "args": ["dark"]}),
                json!({"device": "booted", "operation": "orientation", "args": ["portrait"]}),
                json!({"device": "booted", "operation": "content_size", "args": ["large"]}),
                json!({"device": "booted", "operation": "content_size"}),
                json!({"device": "booted", "operation": "increase_contrast", "args": ["enabled"]}),
                json!({"device": "booted", "operation": "shake"}),
            ],
            "sim.status_bar" => vec![
                json!({"device": "booted", "operation": "clear"}),
                json!({"device": "booted", "operation": "override", "args": ["--time", "9:41"]}),
            ],
            "sim.location" => vec![
                json!({"device": "booted", "operation": "clear"}),
                json!({"device": "booted", "operation": "set", "args": ["37.77,-122.41"]}),
                json!({"device": "booted", "operation": "start", "args": ["37.7,-122.4", "37.8,-122.5"]}),
            ],
            "sim.push" => {
                vec![json!({"device": "booted", "bundle_id": "com.x.app", "payload": {"aps": {}}})]
            }
            _ => sample_extra_param_objects(spec),
        }
    }

    fn sample_extra_param_objects(spec: &CommandSpec) -> Vec<Value> {
        match spec.rpc_method {
            "sim.biometric" => vec![
                json!({"device":"booted","operation":"status"}),
                json!({"device":"booted","operation":"match","type":"face"}),
            ],
            "sim.privacy" => vec![
                json!({"device": "booted", "action": "grant", "args": ["photos", "com.x.app"]}),
                json!({"device": "booted", "action": "revoke", "args": ["camera", "com.x.app"]}),
                json!({"device": "booted", "action": "reset", "args": ["all"]}),
                json!({"device": "booted", "action": "grant", "args": ["faceid", "com.x.app"]}),
                json!({"device": "booted", "action": "grant", "args": ["location-always", "com.x.app"]}),
            ],
            "sim.log" => vec![
                json!({"device": "booted", "action": "show", "args": ["--last", "5m"]}),
                json!({"device": "booted", "action": "stream", "args": ["--style", "compact"]}),
            ],
            "sim.xctest" => vec![
                json!({"action": "parse", "args": ["suite.xctestrun", "--json"]}),
                json!({"action": "shard", "args": ["pool", "--xctestrun", "s.xctestrun"]}),
                json!({"action": "coverage", "args": ["--profdata", "a.profdata", "--binary", "app"]}),
                json!({"action": "merge-lcov", "args": ["a.info", "-o", "out.info"]}),
                json!({"action": "report", "args": ["--events", "events.log"]}),
                json!({"action": "run", "args": ["pool", "--xctestrun", "s.xctestrun", "--dry-run"]}),
            ],
            "sim.a11y" => vec![
                json!({"action": "snapshot", "args": ["booted", "--ocr", "--json"]}),
                json!({"action": "diff", "args": ["prev.json", "next.json", "--json"]}),
                json!({"action": "audit", "args": ["snap.json", "--strict", "--json"]}),
                json!({"action": "ocr", "args": ["screen.png", "--json"]}),
                json!({"action": "tap", "args": ["booted", "@e1"]}),
                json!({"action": "wait", "args": ["booted", "--text", "Settings"]}),
            ],
            _ => sample_stage_i_dx_param_objects(spec),
        }
    }

    fn sample_stage_i_dx_param_objects(spec: &CommandSpec) -> Vec<Value> {
        match spec.rpc_method {
            "sim.web_inspector" => vec![
                json!({"device": "booted", "action": "targets", "args": ["--json"]}),
                json!({"device": "booted", "action": "eval", "args": ["t1", "1+1"]}),
                json!({"device": "booted", "action": "dom", "args": ["t1", "--depth", "2"]}),
                json!({"device": "booted", "action": "navigate", "args": ["https://example.com"]}),
                json!({"device": "booted", "action": "console", "args": ["--json"]}),
            ],
            "sim.profile" => vec![
                json!({"action": "record", "args": ["booted", "--duration", "1"]}),
                json!({"action": "fold", "args": ["--input", "perf.script"]}),
                json!({"action": "flamegraph", "args": ["-i", "perf.folded", "-o", "out.svg"]}),
                json!({"action": "inspect", "args": ["--input", "perf.data", "--json"]}),
            ],
            "sim.net" => vec![
                json!({"action": "rule-add", "args": ["booted", "--url", "https://*", "--action", "mock"]}),
                json!({"action": "rule-list", "args": ["booted", "--json"]}),
                json!({"action": "rule-clear", "args": ["booted"]}),
                json!({"action": "capture", "args": ["booted", "--json"]}),
                json!({"action": "export-har", "args": ["booted", "-o", "out.har"]}),
                json!({"action": "simulate", "args": ["booted", "--url", "https://example.com"]}),
            ],
            "sim.debugserver" => vec![
                json!({"action": "probe", "args": ["booted", "--arch", "arm64", "--json"]}),
                json!({"action": "lldb-config", "args": ["booted", "--port", "2158"]}),
                json!({"action": "serve", "args": ["booted", "--listen", "127.0.0.1:0"]}),
            ],
            _ => vec![default_params_object(spec)],
        }
    }

    fn default_params_object(spec: &CommandSpec) -> Value {
        let mut map = Map::new();
        for p in spec.params {
            if !p.required {
                continue;
            }
            let val = match p.kind {
                ParamKind::String => {
                    let chosen = p.enum_values.first().copied().unwrap_or("sample");
                    Value::String(chosen.to_owned())
                }
                ParamKind::Boolean => Value::Bool(false),
                ParamKind::Integer | ParamKind::Number => json!(1),
                ParamKind::StringList => json!(["item1"]),
                ParamKind::JsonOrString => json!({"ok": true}),
            };
            map.insert(p.name.to_owned(), val);
        }
        Value::Object(map)
    }
}
