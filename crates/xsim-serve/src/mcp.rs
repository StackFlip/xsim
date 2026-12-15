//! HTTP `POST /mcp` JSON-RPC 2.0 endpoint for remote simulator observation & HID control (`#[forbid(unsafe_code)]`).

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::audio::AudioServer;
use crate::config::SimctlControlConfig;
use crate::frame_store::{DisplayOrientation, FrameStore, ScreenshotError};
use crate::http::SwipeTiming;
use crate::hub::{SelfHubDescriptor, discover_fleet_devices};
use crate::input::InputForwarder;
use crate::opus_ogg::opus_available;
use crate::websocket::base64_encode;
use crate::{HardwareButton, InputEvent};

const MAX_MCP_BODY_BYTES: usize = 1024 * 1024;
const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    jsonrpc: String,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
struct JsonRpcError {
    code: i32,
    message: String,
}

/// Shared execution context passed from `http.rs` into `POST /mcp`.
#[derive(Debug)]
pub struct McpDispatchCtx<'a> {
    pub store: &'a FrameStore,
    pub input: &'a InputForwarder,
    pub audio: Option<&'a AudioServer>,
    pub state_dir: Option<&'a Path>,
    pub self_desc: SelfHubDescriptor,
    pub control: Option<&'a SimctlControlConfig>,
}

/// Execute one HTTP `POST /mcp` JSON-RPC 2.0 request and return `(http_status, json_body)`.
#[must_use]
pub fn handle_mcp_http(ctx: &McpDispatchCtx<'_>, body: &[u8]) -> (u16, String) {
    if body.len() > MAX_MCP_BODY_BYTES {
        return err_resp(Value::Null, -32600, "MCP request exceeds 1 MiB limit", 413);
    }
    let req: JsonRpcRequest = match serde_json::from_slice(body) {
        Ok(r) => r,
        Err(e) => return err_resp(Value::Null, -32700, &format!("invalid JSON: {e}"), 400),
    };
    if req.jsonrpc != "2.0" {
        return err_resp(
            req.id.unwrap_or(Value::Null),
            -32600,
            "jsonrpc must be 2.0",
            400,
        );
    }
    if req.method == "notifications/initialized" && req.id.is_none() {
        return (202, String::new());
    }
    let id = req.id.unwrap_or(Value::Null);
    match req.method.as_str() {
        "initialize" => ok_resp(
            id,
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "xsim-serve",
                    "version": env!("CARGO_PKG_VERSION"),
                },
            }),
        ),
        "ping" => ok_resp(id, json!({})),
        "tools/list" => ok_resp(id, json!({ "tools": mcp_tool_catalog() })),
        "tools/call" => dispatch_tool_call(ctx, id, &req.params),
        other => err_resp(id, -32601, &format!("unknown MCP method `{other}`"), 200),
    }
}

fn dispatch_tool_call(ctx: &McpDispatchCtx<'_>, id: Value, params: &Value) -> (u16, String) {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return err_resp(id, -32602, "missing string field `params.name`", 200);
    };
    let args = params.get("arguments").unwrap_or(&Value::Null);
    match execute_tool(ctx, name, args) {
        Ok(content) => ok_resp(id, json!({ "content": content, "isError": false })),
        Err(msg) => ok_resp(
            id,
            json!({
                "content": [{ "type": "text", "text": msg }],
                "isError": true
            }),
        ),
    }
}

fn execute_tool(ctx: &McpDispatchCtx<'_>, name: &str, args: &Value) -> Result<Value, String> {
    match name {
        "xsim.serve_health" => tool_serve_health(ctx, args),
        "xsim.list_displays" => Ok(json!([{
            "type": "text",
            "text": serde_json::to_string(&ctx.store.displays()).map_err(|e| e.to_string())?
        }])),
        "xsim.list_devices" => {
            let devs = discover_fleet_devices(ctx.state_dir, &ctx.self_desc);
            Ok(json!([{
                "type": "text",
                "text": serde_json::to_string(&devs).map_err(|e| e.to_string())?
            }]))
        }
        "xsim.screenshot" => tool_screenshot(ctx, args),
        "xsim.tap" => tool_tap(ctx.input, ctx.store.orientation(), args),
        "xsim.swipe" => tool_swipe(ctx.input, ctx.store.orientation(), args),
        "xsim.key_press" => tool_key_press(ctx.input, args),
        "xsim.button" => tool_button(ctx.input, args),
        "xsim.clipboard_get" => tool_clipboard_get(ctx.control),
        "xsim.clipboard_set" => tool_clipboard_set(ctx.control, args),
        other => Err(format!("unknown MCP tool `{other}`")),
    }
}

fn tool_serve_health(ctx: &McpDispatchCtx<'_>, args: &Value) -> Result<Value, String> {
    let display_id = parse_opt_u32(args, "display_id")?.unwrap_or(0);
    let ah = ctx.audio.map(AudioServer::health);
    let report = ctx.store.health_for_display(
        display_id,
        ctx.input.is_connected(),
        ah.as_ref().is_some_and(|a| a.connected),
        ah.as_ref().map_or(0, |a| a.frames_received),
        ah.as_ref().map(|a| a.backend.to_owned()),
        opus_available(),
    );
    Ok(json!([{
        "type": "text",
        "text": serde_json::to_string(&report).map_err(|e| e.to_string())?
    }]))
}

fn tool_screenshot(ctx: &McpDispatchCtx<'_>, args: &Value) -> Result<Value, String> {
    let display_id = parse_opt_u32(args, "display_id")?.unwrap_or(0);
    let screenshot = ctx
        .store
        .screenshot_png(display_id, false)
        .map_err(|err| match err {
            ScreenshotError::NoFrame => format!("no frame ingested for display_id {display_id}"),
            ScreenshotError::Retryable => format!(
                "frame temporarily unavailable for display_id {display_id}, retry the screenshot"
            ),
            ScreenshotError::Encode(detail) => detail,
        })?;
    let b64 = base64_encode(&screenshot.bytes);
    Ok(json!([{
        "type": "image",
        "data": b64,
        "mimeType": "image/png"
    }]))
}

fn tool_tap(
    input: &InputForwarder,
    orientation: DisplayOrientation,
    args: &Value,
) -> Result<Value, String> {
    let x = norm_bp(req_f64(args, "x_norm")?)?;
    let y = norm_bp(req_f64(args, "y_norm")?)?;
    let (x, y) = orientation.transform_viewport_bp(x, y);
    let _seq1 = input.forward_event(InputEvent::TouchDown {
        x_norm_bp: x,
        y_norm_bp: y,
    })?;
    let _seq2 = input.forward_event(InputEvent::TouchUp {
        x_norm_bp: x,
        y_norm_bp: y,
    })?;
    Ok(json!([{ "type": "text", "text": r#"{"ok":true,"action":"tap"}"# }]))
}

fn tool_swipe(
    input: &InputForwarder,
    orientation: DisplayOrientation,
    args: &Value,
) -> Result<Value, String> {
    let from = orientation.transform_viewport_bp(
        norm_bp(req_f64(args, "x1_norm")?)?,
        norm_bp(req_f64(args, "y1_norm")?)?,
    );
    let to = orientation.transform_viewport_bp(
        norm_bp(req_f64(args, "x2_norm")?)?,
        norm_bp(req_f64(args, "y2_norm")?)?,
    );
    let steps = parse_opt_u32(args, "steps")?.unwrap_or(6).clamp(1, 40);
    let timing = SwipeTiming::new(
        parse_opt_u64(args, "duration_ms")?,
        parse_opt_u64(args, "hold_ms")?,
    );
    timing.send(|event| input.forward_event(event), from, to, steps)?;
    Ok(json!([{ "type": "text", "text": r#"{"ok":true,"action":"swipe"}"# }]))
}

fn tool_key_press(input: &InputForwarder, args: &Value) -> Result<Value, String> {
    let usage_raw = args
        .get("hid_usage")
        .and_then(Value::as_u64)
        .ok_or_else(|| "missing integer `hid_usage`".to_owned())?;
    let hid_usage = u16::try_from(usage_raw).map_err(|_| "hid_usage exceeds u16".to_owned())?;
    let pressed = args.get("pressed").and_then(Value::as_bool).unwrap_or(true);
    let _seq = input.forward_event(InputEvent::KeyPress { hid_usage, pressed })?;
    Ok(json!([{ "type": "text", "text": r#"{"ok":true,"action":"key_press"}"# }]))
}

fn tool_button(input: &InputForwarder, args: &Value) -> Result<Value, String> {
    let btn_name = args
        .get("button")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing string `button`".to_owned())?;
    let button = match btn_name.to_ascii_lowercase().as_str() {
        "home" => HardwareButton::Home,
        "ringer" => HardwareButton::Ringer,
        "volume_up" => HardwareButton::VolumeUp,
        "volume_down" => HardwareButton::VolumeDown,
        "lock" | "power" => HardwareButton::Lock,
        other => return Err(format!("unknown hardware button `{other}`")),
    };
    if let Some(pressed) = args.get("pressed").and_then(Value::as_bool) {
        let _seq = input.forward_event(InputEvent::HardwareButton { button, pressed })?;
    } else {
        let _seq = input.forward_event(InputEvent::HardwareButtonTap { button })?;
    }
    Ok(json!([{ "type": "text", "text": r#"{"ok":true,"action":"button"}"# }]))
}

fn tool_clipboard_get(control: Option<&SimctlControlConfig>) -> Result<Value, String> {
    let text = crate::http::run_clipboard_paste(control)?;
    Ok(json!([{ "type": "text", "text": serde_json::json!({ "text": text }).to_string() }]))
}

fn tool_clipboard_set(
    control: Option<&SimctlControlConfig>,
    args: &Value,
) -> Result<Value, String> {
    let text = args
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing string `text`".to_owned())?;
    crate::http::run_clipboard_copy(control, text)?;
    Ok(json!([{ "type": "text", "text": r#"{"ok":true,"action":"clipboard_set"}"# }]))
}

fn mcp_tool_catalog() -> Value {
    json!([
        { "name": "xsim.serve_health", "description": "Inspect live frame/audio/display metrics", "inputSchema": { "type": "object", "properties": { "display_id": { "type": "integer", "minimum": 0 } } } },
        { "name": "xsim.list_displays", "description": "List active display_id streams", "inputSchema": { "type": "object", "properties": {} } },
        { "name": "xsim.list_devices", "description": "List fleet simulator devices discovered by the hub", "inputSchema": { "type": "object", "properties": {} } },
        { "name": "xsim.screenshot", "description": "Capture PNG screenshot for display_id", "inputSchema": { "type": "object", "properties": { "display_id": { "type": "integer", "minimum": 0 } } } },
        { "name": "xsim.tap", "description": "Send normalized touch tap", "inputSchema": { "type": "object", "required": ["x_norm", "y_norm"], "properties": { "x_norm": { "type": "number" }, "y_norm": { "type": "number" } } } },
        { "name": "xsim.swipe", "description": "Send normalized touch swipe gesture", "inputSchema": {
            "type": "object", "required": ["x1_norm", "y1_norm", "x2_norm", "y2_norm"],
            "properties": {
                "x1_norm": { "type": "number" }, "y1_norm": { "type": "number" },
                "x2_norm": { "type": "number" }, "y2_norm": { "type": "number" },
                "steps": { "type": "integer" },
                "duration_ms": { "type": "integer", "default": SwipeTiming::DEFAULT_MS,
                    "minimum": SwipeTiming::MIN_MS, "maximum": SwipeTiming::MAX_MS },
                "hold_ms": { "type": "integer", "default": 0,
                    "minimum": 0, "maximum": SwipeTiming::MAX_HOLD_MS }
            }
        } },
        { "name": "xsim.key_press", "description": "Send USB HID keyboard press/release", "inputSchema": { "type": "object", "required": ["hid_usage"], "properties": { "hid_usage": { "type": "integer" }, "pressed": { "type": "boolean" } } } },
        { "name": "xsim.button", "description": "Tap or press a hardware button", "inputSchema": { "type": "object", "required": ["button"], "properties": { "button": { "type": "string" }, "pressed": { "type": "boolean" } } } },
        { "name": "xsim.clipboard_get", "description": "Read device pasteboard", "inputSchema": { "type": "object", "properties": {} } },
        { "name": "xsim.clipboard_set", "description": "Write text to device pasteboard", "inputSchema": { "type": "object", "required": ["text"], "properties": { "text": { "type": "string" } } } }
    ])
}

fn req_f64(args: &Value, key: &str) -> Result<f64, String> {
    args.get(key)
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .ok_or_else(|| format!("missing finite number `{key}`"))
}

fn parse_opt_u64(args: &Value, key: &str) -> Result<Option<u64>, String> {
    let Some(val) = args.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    val.as_u64()
        .map(Some)
        .ok_or_else(|| format!("field `{key}` must be a non-negative integer"))
}

fn parse_opt_u32(args: &Value, key: &str) -> Result<Option<u32>, String> {
    parse_opt_u64(args, key)?
        .map(|raw| u32::try_from(raw).map_err(|_| format!("field `{key}` exceeds u32")))
        .transpose()
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "norm is clamped to [0.0, 1.0] * 10000.0 so result fits in 0..=10000"
)]
fn norm_bp(norm: f64) -> Result<u16, String> {
    if !(0.0..=1.0).contains(&norm) {
        return Err(format!("normalized coordinate {norm} out of [0.0, 1.0]"));
    }
    Ok((norm * 10_000.0).round() as u16)
}

fn ok_resp(id: Value, result: Value) -> (u16, String) {
    let body = serde_json::to_string(&JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result: Some(result),
        error: None,
    })
    .unwrap_or_else(|_| {
        r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"serialize error"}}"#
            .to_owned()
    });
    (200, body)
}

fn err_resp(id: Value, code: i32, message: &str, http_status: u16) -> (u16, String) {
    let body = serde_json::to_string(&JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result: None,
        error: Some(JsonRpcError {
            code,
            message: message.to_owned(),
        }),
    })
    .unwrap_or_else(|_| {
        r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"serialize error"}}"#
            .to_owned()
    });
    (http_status, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Instant;

    use crate::frame_store::{FrameTransport, RawFrame};
    use crate::ingest::XSIM_FRAME_BGRA;

    #[test]
    fn swipe_schema_advertises_optional_timing_bounds() {
        let catalog = mcp_tool_catalog();
        let swipe = catalog
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "xsim.swipe")
            .unwrap();
        let schema = &swipe["inputSchema"];
        assert_eq!(
            schema["required"],
            json!(["x1_norm", "y1_norm", "x2_norm", "y2_norm"])
        );
        for (key, default, minimum, maximum) in
            [("duration_ms", 220, 20, 5000), ("hold_ms", 0, 0, 3000)]
        {
            let prop = &schema["properties"][key];
            assert_eq!(prop["type"], "integer");
            assert_eq!(prop["default"], default);
            assert_eq!(prop["minimum"], minimum);
            assert_eq!(prop["maximum"], maximum);
        }
    }

    #[test]
    fn swipe_rejects_invalid_timing_before_attempting_touch_down() {
        let input = InputForwarder::new();
        let mut args = json!({"x1_norm":0, "y1_norm":0, "x2_norm":1, "y2_norm":1});
        for key in ["duration_ms", "hold_ms"] {
            for bad in [json!(-1), json!(1.5), json!("220"), json!(true)] {
                args[key] = bad;
                assert_eq!(
                    tool_swipe(&input, DisplayOrientation::Portrait, &args).unwrap_err(),
                    format!("field `{key}` must be a non-negative integer")
                );
            }
            args[key] = json!(u64::MAX);
            assert_eq!(parse_opt_u64(&args, key).unwrap(), Some(u64::MAX));
        }
        args["x2_norm"] = json!(1.1);
        assert!(
            tool_swipe(&input, DisplayOrientation::Portrait, &args)
                .unwrap_err()
                .contains("out of")
        );
    }

    #[test]
    fn mcp_http_endpoint_initializes_lists_tools_and_takes_display_screenshot() {
        let store = FrameStore::new();
        let input = InputForwarder::new();
        let frame = RawFrame {
            seq: 4,
            width: 8,
            height: 8,
            bytes_per_row: 32,
            pixel_format: XSIM_FRAME_BGRA,
            transport: FrameTransport::Inline,
            received_at: Instant::now(),
            pixels: Arc::from(vec![0x7f_u8; 8 * 8 * 4]),
        };
        store.publish_display(1, frame, 50);
        let ctx = McpDispatchCtx {
            store: &store,
            input: &input,
            audio: None,
            state_dir: None,
            self_desc: SelfHubDescriptor {
                udid: "SIM-1".to_owned(),
                name: "iPad Pro".to_owned(),
                http_addr: None,
                display_ids: vec![0, 1],
            },
            control: None,
        };
        let (st, init) = handle_mcp_http(
            &ctx,
            br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
        );
        assert_eq!(st, 200);
        assert!(init.contains(MCP_PROTOCOL_VERSION));

        let (st2, tools) = handle_mcp_http(
            &ctx,
            br#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
        );
        assert_eq!(st2, 200);
        assert!(tools.contains("xsim.screenshot"));
        assert!(tools.contains("xsim.list_displays"));

        let (st3, shot) = handle_mcp_http(
            &ctx,
            br#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"xsim.screenshot","arguments":{"display_id":1}}}"#,
        );
        assert_eq!(st3, 200);
        assert!(shot.contains("image/png"));
        assert!(!shot.contains(r#""isError":true"#));
    }
}
