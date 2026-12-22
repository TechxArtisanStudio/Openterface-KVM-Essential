//! MCP tool definitions, JSON argument validation and result assembly.
//!
//! Tool names follow the Qt Openterface MCP naming where practical, with
//! modern string chords and pixel coordinates. `tools/list` order is fixed.

use std::collections::BTreeSet;
use std::time::Instant;

use serde_json::{json, Map, Value};

use crate::base64;
use crate::controller::{
    CaptureRequest, CoordinateSpace, ImageFormat, KeyPressRequest, KvmController, MouseButtonName,
    MouseClickRequest, MouseDragRequest, MouseScrollRequest, Region, ScrollDirection, ToolError,
    ToolResult, TypeTextRequest, UsbTarget,
};

/// Maximum length of `keyboard_type_text` input in characters.
pub const MAX_TYPE_TEXT_CHARS: usize = 4000;
/// Maximum number of chords in `keyboard_send_keys`.
pub const MAX_SEND_KEYS: usize = 64;

/// Which tools are exposed by `tools/list` and accepted by `tools/call`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolConfig {
    /// Expose `usb_switch` (off by default; dangerous role switch).
    pub enable_usb_tools: bool,
    /// Optional whitelist (`--mcp-tools`). `None` exposes all eligible tools.
    pub allowed: Option<BTreeSet<String>>,
}

impl ToolConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_usb_tools(mut self, enable: bool) -> Self {
        self.enable_usb_tools = enable;
        self
    }

    pub fn with_allowed<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allowed = Some(names.into_iter().map(Into::into).collect());
        self
    }

    pub fn allows(&self, name: &str) -> bool {
        if name == "usb_switch" && !self.enable_usb_tools {
            return false;
        }
        match &self.allowed {
            Some(allowed) => allowed.contains(name),
            None => true,
        }
    }

    /// Definitions in the stable order exposed by `tools/list`.
    pub fn definitions(&self) -> Vec<Value> {
        tool_definitions()
            .into_iter()
            .filter(|tool| self.allows(tool["name"].as_str().unwrap_or_default()))
            .collect()
    }

    /// Complete `tools/list` result object.
    pub fn list_result(&self) -> Value {
        json!({ "tools": self.definitions() })
    }
}

/// Errors from a tool call that should be reported as JSON-RPC errors
/// (`-32602` Invalid params). Backend/controller failures are returned as a
/// normal [`ToolResult`] with `isError: true` instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCallError {
    UnknownTool(String),
    InvalidParams(String),
}

impl std::fmt::Display for ToolCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ToolCallError::UnknownTool(name) => write!(f, "Unknown tool: {name}"),
            ToolCallError::InvalidParams(message) => write!(f, "Invalid params: {message}"),
        }
    }
}

impl std::error::Error for ToolCallError {}

fn invalid(message: impl Into<String>) -> ToolCallError {
    ToolCallError::InvalidParams(message.into())
}

fn coordinate_space_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["pixels", "normalized"],
        "default": "pixels",
        "description": "Coordinate space: 'pixels' (video pixels, default) or 'normalized' (0-4096, Qt compatible)."
    })
}

fn button_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["left", "right", "middle"],
        "default": "left"
    })
}

/// Static list of every tool definition in exposure order.
pub fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "system_status",
            "description": "Return KVM session status: connection state, device/profile, video format and resolution, HDMI status, chip/firmware, serial port, keyboard layout, input counters and last saved screenshot.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "name": "capture_screen",
            "description": "Capture the current target screen as an image (JPEG by default, PNG optional). Returns base64 image content plus JSON metadata. With fresh=true (default) waits for a new frame after the request; set save=true to also write the screenshot to the configured directory.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "format": {
                        "type": "string",
                        "enum": ["jpeg", "png"],
                        "default": "jpeg"
                    },
                    "quality": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "default": 85
                    },
                    "region": {
                        "type": "object",
                        "description": "Crop rectangle in source video pixels.",
                        "properties": {
                            "x": {"type": "integer", "minimum": 0},
                            "y": {"type": "integer", "minimum": 0},
                            "width": {"type": "integer", "minimum": 1},
                            "height": {"type": "integer", "minimum": 1}
                        },
                        "required": ["x", "y", "width", "height"]
                    },
                    "max_width": {
                        "type": "integer",
                        "minimum": 320,
                        "maximum": 4096,
                        "description": "Scale the image down to at most this width (never upscales)."
                    },
                    "fresh": {
                        "type": "boolean",
                        "default": true,
                        "description": "Wait for a frame captured after this request."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 60000,
                        "default": 1500
                    },
                    "save": {
                        "type": "boolean",
                        "default": false,
                        "description": "Also save the screenshot to the screenshot directory and report saved_path."
                    }
                }
            }
        }),
        json!({
            "name": "capture_last_image",
            "description": "Return the most recently saved screenshot file as an image (base64) with its path and dimensions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "format": {
                        "type": "string",
                        "enum": ["jpeg", "png"],
                        "description": "Optionally convert the saved image to this format."
                    }
                }
            }
        }),
        json!({
            "name": "mouse_move_absolute",
            "description": "Move the target pointer to an absolute position. Coordinates default to video pixels (space='pixels'); space='normalized' uses the 0-4096 range of the CH9329 absolute mouse. Out-of-range values are clamped.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x": {"type": "integer"},
                    "y": {"type": "integer"},
                    "space": coordinate_space_schema()
                },
                "required": ["x", "y"]
            }
        }),
        json!({
            "name": "mouse_click",
            "description": "Move the pointer (when x/y are given), then click the selected mouse button count times with hold and interval timing.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x": {"type": "integer"},
                    "y": {"type": "integer"},
                    "button": button_schema(),
                    "count": {"type": "integer", "minimum": 1, "maximum": 3, "default": 1},
                    "interval_ms": {"type": "integer", "minimum": 0, "maximum": 5000, "default": 80},
                    "hold_ms": {"type": "integer", "minimum": 0, "maximum": 5000, "default": 30},
                    "space": coordinate_space_schema()
                }
            }
        }),
        json!({
            "name": "mouse_drag",
            "description": "Press a mouse button at (from_x, from_y), move to (to_x, to_y) through linear steps, then release.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "from_x": {"type": "integer"},
                    "from_y": {"type": "integer"},
                    "to_x": {"type": "integer"},
                    "to_y": {"type": "integer"},
                    "button": button_schema(),
                    "steps": {"type": "integer", "minimum": 1, "maximum": 128, "default": 12},
                    "duration_ms": {"type": "integer", "minimum": 0, "maximum": 10000, "default": 300},
                    "space": coordinate_space_schema()
                },
                "required": ["from_x", "from_y", "to_x", "to_y"]
            }
        }),
        json!({
            "name": "mouse_scroll",
            "description": "Scroll the mouse wheel up or down by a number of lines, optionally moving to x/y first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "direction": {"type": "string", "enum": ["up", "down"]},
                    "lines": {"type": "integer", "minimum": 1, "maximum": 50, "default": 3},
                    "x": {"type": "integer"},
                    "y": {"type": "integer"},
                    "space": coordinate_space_schema()
                },
                "required": ["direction"]
            }
        }),
        json!({
            "name": "mouse_move_relative",
            "description": "Move the pointer by a relative pixel delta (relative mouse mode).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dx": {"type": "integer"},
                    "dy": {"type": "integer"}
                },
                "required": ["dx", "dy"]
            }
        }),
        json!({
            "name": "keyboard_type_text",
            "description": "Type text on the target using the active keyboard layout (Shift/AltGr/dead-key sequences). Newlines and tabs map to Enter and Tab; characters the layout cannot produce are skipped and reported. Maximum 4000 characters.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": {"type": "string", "minLength": 1, "maxLength": 4000},
                    "interval_ms": {"type": "integer", "minimum": 0, "maximum": 1000, "default": 8}
                },
                "required": ["text"]
            }
        }),
        json!({
            "name": "keyboard_press_key",
            "description": "Press and release a key or chord such as 'Enter', 'ctrl+c', 'alt+F4' or 'cmd+space', optionally repeating it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": {"type": "string", "minLength": 1},
                    "hold_ms": {"type": "integer", "minimum": 0, "maximum": 5000, "default": 0},
                    "repeat": {"type": "integer", "minimum": 1, "maximum": 20, "default": 1}
                },
                "required": ["key"]
            }
        }),
        json!({
            "name": "keyboard_send_keys",
            "description": "Send a sequence of key chords in order, e.g. ['ctrl+a', 'ctrl+c'].",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "keys": {
                        "oneOf": [
                            {"type": "string", "minLength": 1},
                            {
                                "type": "array",
                                "items": {"type": "string", "minLength": 1},
                                "minItems": 1,
                                "maxItems": 64
                            }
                        ]
                    },
                    "hold_ms": {"type": "integer", "minimum": 0, "maximum": 5000, "default": 0}
                },
                "required": ["keys"]
            }
        }),
        json!({
            "name": "keyboard_function_key",
            "description": "Press a function key F1-F12.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": {
                        "type": "string",
                        "enum": ["F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12"]
                    },
                    "hold_ms": {"type": "integer", "minimum": 0, "maximum": 5000, "default": 0}
                },
                "required": ["key"]
            }
        }),
        json!({
            "name": "keyboard_ctrl_alt_del",
            "description": "Send Ctrl+Alt+Delete to the target.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "name": "keyboard_key_down",
            "description": "Hold a key or modifier down across tool calls (auto-released after 5 seconds or by keyboard_release_all).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": {"type": "string", "minLength": 1}
                },
                "required": ["key"]
            }
        }),
        json!({
            "name": "keyboard_key_up",
            "description": "Release a key previously held with keyboard_key_down.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": {"type": "string", "minLength": 1}
                },
                "required": ["key"]
            }
        }),
        json!({
            "name": "keyboard_release_all",
            "description": "Release all held keys and mouse buttons and cancel any in-progress text typing.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "name": "keyboard_set_layout",
            "description": "Switch the target keyboard layout (for example qwerty_us, qwertz_de, azerty_fr, japanese) and persist it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "layout": {"type": "string", "minLength": 1}
                },
                "required": ["layout"]
            }
        }),
        json!({
            "name": "usb_switch",
            "description": "Switch the device USB role between host and target (requires --mcp-enable-usb-tools).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": {"type": "string", "enum": ["host", "target"]}
                },
                "required": ["target"]
            }
        }),
    ]
}

/// Validate a JSON value as an integer within `[min, max]`.
fn integer_in_range(
    map: &Map<String, Value>,
    field: &str,
    default: Option<i64>,
    min: i64,
    max: i64,
) -> Result<i64, ToolCallError> {
    let value = match map.get(field) {
        None | Some(Value::Null) => {
            return default.ok_or_else(|| invalid(format!("missing required parameter '{field}'")))
        }
        Some(value) => value,
    };
    let number = match value {
        Value::Number(number) => number,
        _ => return Err(invalid(format!("parameter '{field}' must be an integer"))),
    };
    let integer = if let Some(value) = number.as_i64() {
        value
    } else if let Some(value) = number.as_u64() {
        i64::try_from(value).map_err(|_| {
            invalid(format!(
                "parameter '{field}' is out of range ({min}..{max})"
            ))
        })?
    } else {
        return Err(invalid(format!("parameter '{field}' must be an integer")));
    };
    if integer < min || integer > max {
        return Err(invalid(format!(
            "parameter '{field}' must be between {min} and {max}"
        )));
    }
    Ok(integer)
}

fn required_i64(map: &Map<String, Value>, field: &str) -> Result<i64, ToolCallError> {
    integer_in_range(map, field, None, i64::MIN, i64::MAX)
}

fn optional_i64(map: &Map<String, Value>, field: &str) -> Result<Option<i64>, ToolCallError> {
    match map.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => Ok(Some(integer_in_range(
            map,
            field,
            Some(0),
            i64::MIN,
            i64::MAX,
        )?)),
    }
}

fn bounded_u64(
    map: &Map<String, Value>,
    field: &str,
    default: Option<u64>,
    min: u64,
    max: u64,
) -> Result<u64, ToolCallError> {
    let default = default.map(|value| value as i64);
    let min_i64 = i64::try_from(min).unwrap_or(i64::MIN);
    let max_i64 = i64::try_from(max).unwrap_or(i64::MAX);
    let value = integer_in_range(map, field, default, min_i64, max_i64)?;
    Ok(value as u64)
}

fn required_str(map: &Map<String, Value>, field: &str) -> Result<String, ToolCallError> {
    match map.get(field) {
        None | Some(Value::Null) => Err(invalid(format!("missing required parameter '{field}'"))),
        Some(Value::String(value)) => {
            if value.trim().is_empty() {
                Err(invalid(format!("parameter '{field}' must not be empty")))
            } else {
                Ok(value.clone())
            }
        }
        Some(_) => Err(invalid(format!("parameter '{field}' must be a string"))),
    }
}

fn optional_str(map: &Map<String, Value>, field: &str) -> Result<Option<String>, ToolCallError> {
    match map.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(invalid(format!("parameter '{field}' must be a string"))),
    }
}

fn optional_bool(
    map: &Map<String, Value>,
    field: &str,
    default: bool,
) -> Result<bool, ToolCallError> {
    match map.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(invalid(format!("parameter '{field}' must be a boolean"))),
    }
}

fn parse_space(map: &Map<String, Value>) -> Result<CoordinateSpace, ToolCallError> {
    match optional_str(map, "space")? {
        None => Ok(CoordinateSpace::Pixels),
        Some(value) => CoordinateSpace::parse(&value)
            .ok_or_else(|| invalid("parameter 'space' must be \"pixels\" or \"normalized\"")),
    }
}

fn parse_button(map: &Map<String, Value>) -> Result<MouseButtonName, ToolCallError> {
    match optional_str(map, "button")? {
        None => Ok(MouseButtonName::Left),
        Some(value) => MouseButtonName::parse(&value)
            .ok_or_else(|| invalid("parameter 'button' must be \"left\", \"right\" or \"middle\"")),
    }
}

fn parse_region(map: &Map<String, Value>) -> Result<Option<Region>, ToolCallError> {
    match map.get("region") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(region)) => {
            let x = required_u32_nested(region, "region.x", "x")?;
            let y = required_u32_nested(region, "region.y", "y")?;
            let width = required_positive_u32_nested(region, "region.width", "width")?;
            let height = required_positive_u32_nested(region, "region.height", "height")?;
            Ok(Some(Region {
                x,
                y,
                width,
                height,
            }))
        }
        Some(_) => Err(invalid("parameter 'region' must be an object")),
    }
}

fn nested_integer(
    map: &Map<String, Value>,
    label: &str,
    field: &str,
    min: i64,
    max: i64,
) -> Result<i64, ToolCallError> {
    let value = match map.get(field) {
        None | Some(Value::Null) => {
            return Err(invalid(format!("missing required parameter '{label}'")))
        }
        Some(Value::Number(number)) => number,
        Some(_) => return Err(invalid(format!("parameter '{label}' must be an integer"))),
    };
    let integer = if let Some(value) = value.as_i64() {
        value
    } else if let Some(value) = value.as_u64() {
        i64::try_from(value).map_err(|_| {
            invalid(format!(
                "parameter '{label}' is out of range ({min}..{max})"
            ))
        })?
    } else {
        return Err(invalid(format!("parameter '{label}' must be an integer")));
    };
    if integer < min || integer > max {
        return Err(invalid(format!(
            "parameter '{label}' must be between {min} and {max}"
        )));
    }
    Ok(integer)
}

fn required_u32_nested(
    map: &Map<String, Value>,
    label: &str,
    field: &str,
) -> Result<u32, ToolCallError> {
    Ok(nested_integer(map, label, field, 0, i64::from(u32::MAX))? as u32)
}

fn required_positive_u32_nested(
    map: &Map<String, Value>,
    label: &str,
    field: &str,
) -> Result<u32, ToolCallError> {
    Ok(nested_integer(map, label, field, 1, i64::from(u32::MAX))? as u32)
}

fn parse_capture_request(map: &Map<String, Value>) -> Result<CaptureRequest, ToolCallError> {
    let format = match optional_str(map, "format")? {
        None => ImageFormat::Jpeg,
        Some(value) => ImageFormat::parse(&value)
            .ok_or_else(|| invalid("parameter 'format' must be \"jpeg\" or \"png\""))?,
    };
    let quality = bounded_u64(map, "quality", Some(85), 1, 100)? as u8;
    let region = parse_region(map)?;
    let max_width = match map.get("max_width") {
        None | Some(Value::Null) => None,
        Some(_) => Some(bounded_u64(map, "max_width", None, 320, 4096)? as u32),
    };
    let fresh = optional_bool(map, "fresh", true)?;
    let timeout_ms = bounded_u64(map, "timeout_ms", Some(1500), 1, 60_000)?;
    let save = optional_bool(map, "save", false)?;
    Ok(CaptureRequest {
        format,
        quality,
        region,
        max_width,
        fresh,
        timeout_ms,
        save,
    })
}

fn action_result(result: Result<Value, ToolError>, start: Instant) -> ToolResult {
    let duration_ms = start.elapsed().as_millis() as u64;
    match result {
        Ok(value) => {
            let mut object = match value {
                Value::Object(map) => map,
                other => {
                    let mut map = Map::new();
                    map.insert("value".into(), other);
                    map
                }
            };
            object.insert("ok".into(), Value::Bool(true));
            object.insert("duration_ms".into(), Value::from(duration_ms));
            ToolResult::text(&Value::Object(object))
        }
        Err(error) => {
            let payload = json!({
                "ok": false,
                "error": error.to_json(),
                "duration_ms": duration_ms
            });
            ToolResult::text_error(&payload)
        }
    }
}

fn capture_content(
    result: Result<crate::controller::ScreenCapture, ToolError>,
    start: Instant,
) -> ToolResult {
    let duration_ms = start.elapsed().as_millis() as u64;
    match result {
        Ok(capture) => {
            let scale = if capture.video_width == 0 {
                1.0
            } else {
                ((f64::from(capture.image_width) / f64::from(capture.video_width)) * 10_000.0)
                    .round()
                    / 10_000.0
            };
            let metadata = json!({
                "ok": true,
                "video_width": capture.video_width,
                "video_height": capture.video_height,
                "image_width": capture.image_width,
                "image_height": capture.image_height,
                "scale": scale,
                "sequence": capture.sequence,
                "age_ms": capture.age_ms,
                "format": capture.format.label(),
                "saved_path": capture.saved_path,
                "duration_ms": duration_ms
            });
            ToolResult {
                content: vec![
                    crate::controller::Content::Image {
                        data: base64::encode(&capture.bytes),
                        mime_type: capture.mime,
                    },
                    crate::controller::Content::Text(metadata.to_string()),
                ],
                is_error: false,
            }
        }
        Err(error) => ToolResult::text_error(&json!({
            "ok": false,
            "error": error.to_json(),
            "duration_ms": duration_ms
        })),
    }
}

fn last_image_content(
    result: Result<crate::controller::SavedImage, ToolError>,
    start: Instant,
) -> ToolResult {
    let duration_ms = start.elapsed().as_millis() as u64;
    match result {
        Ok(image) => ToolResult {
            content: vec![
                crate::controller::Content::Image {
                    data: base64::encode(&image.bytes),
                    mime_type: image.mime,
                },
                crate::controller::Content::Text(
                    json!({
                        "ok": true,
                        "path": image.path,
                        "format": image.format.label(),
                        "width": image.width,
                        "height": image.height,
                        "duration_ms": duration_ms
                    })
                    .to_string(),
                ),
            ],
            is_error: false,
        },
        Err(error) => ToolResult::text_error(&json!({
            "ok": false,
            "error": error.to_json(),
            "duration_ms": duration_ms
        })),
    }
}

/// Validate arguments and execute one tool call.
///
/// Unknown or filtered tools and malformed arguments return
/// [`ToolCallError`] (mapped to JSON-RPC `-32602` by the protocol layer).
/// Controller failures become a successful JSON-RPC response whose tool
/// result has `isError: true`.
pub fn call_tool(
    controller: &mut dyn KvmController,
    config: &ToolConfig,
    name: &str,
    arguments: &Value,
) -> Result<ToolResult, ToolCallError> {
    if !config.allows(name) {
        return Err(ToolCallError::UnknownTool(name.to_string()));
    }
    let empty = Map::new();
    let map = match arguments {
        Value::Null => &empty,
        Value::Object(map) => map,
        _ => return Err(invalid("arguments must be an object")),
    };
    match name {
        "system_status" => {
            let start = Instant::now();
            let status = controller.system_status();
            let duration_ms = start.elapsed().as_millis() as u64;
            let mut object = match status {
                Value::Object(map) => map,
                other => {
                    let mut map = Map::new();
                    map.insert("value".into(), other);
                    map
                }
            };
            object.insert("ok".into(), Value::Bool(true));
            object.insert("duration_ms".into(), Value::from(duration_ms));
            Ok(ToolResult::text(&Value::Object(object)))
        }
        "capture_screen" => {
            let request = parse_capture_request(map)?;
            let start = Instant::now();
            let result = controller.capture_screen(request);
            Ok(capture_content(result, start))
        }
        "capture_last_image" => {
            let format = match optional_str(map, "format")? {
                None => None,
                Some(value) => Some(
                    ImageFormat::parse(&value)
                        .ok_or_else(|| invalid("parameter 'format' must be \"jpeg\" or \"png\""))?,
                ),
            };
            let start = Instant::now();
            let result = controller.capture_last_image(format);
            Ok(last_image_content(result, start))
        }
        "mouse_move_absolute" => {
            let x = required_i64(map, "x")?;
            let y = required_i64(map, "y")?;
            let space = parse_space(map)?;
            let start = Instant::now();
            let result = controller.mouse_move_absolute(x, y, space);
            Ok(action_result(result, start))
        }
        "mouse_click" => {
            let x = optional_i64(map, "x")?;
            let y = optional_i64(map, "y")?;
            if x.is_some() != y.is_some() {
                return Err(invalid(
                    "parameters 'x' and 'y' must be provided together or both omitted",
                ));
            }
            let request = MouseClickRequest {
                x,
                y,
                button: parse_button(map)?,
                count: bounded_u64(map, "count", Some(1), 1, 3)? as u32,
                interval_ms: bounded_u64(map, "interval_ms", Some(80), 0, 5000)?,
                hold_ms: bounded_u64(map, "hold_ms", Some(30), 0, 5000)?,
                space: parse_space(map)?,
            };
            let start = Instant::now();
            let result = controller.mouse_click(request);
            Ok(action_result(result, start))
        }
        "mouse_drag" => {
            let request = MouseDragRequest {
                from_x: required_i64(map, "from_x")?,
                from_y: required_i64(map, "from_y")?,
                to_x: required_i64(map, "to_x")?,
                to_y: required_i64(map, "to_y")?,
                button: parse_button(map)?,
                steps: bounded_u64(map, "steps", Some(12), 1, 128)? as u32,
                duration_ms: bounded_u64(map, "duration_ms", Some(300), 0, 10_000)?,
                space: parse_space(map)?,
            };
            let start = Instant::now();
            let result = controller.mouse_drag(request);
            Ok(action_result(result, start))
        }
        "mouse_scroll" => {
            let direction_value = required_str(map, "direction")?;
            let direction = ScrollDirection::parse(&direction_value)
                .ok_or_else(|| invalid("parameter 'direction' must be \"up\" or \"down\""))?;
            let x = optional_i64(map, "x")?;
            let y = optional_i64(map, "y")?;
            if x.is_some() != y.is_some() {
                return Err(invalid(
                    "parameters 'x' and 'y' must be provided together or both omitted",
                ));
            }
            let request = MouseScrollRequest {
                direction,
                lines: bounded_u64(map, "lines", Some(3), 1, 50)? as u32,
                x,
                y,
                space: parse_space(map)?,
            };
            let start = Instant::now();
            let result = controller.mouse_scroll(request);
            Ok(action_result(result, start))
        }
        "mouse_move_relative" => {
            let dx =
                integer_in_range(map, "dx", None, i64::from(i32::MIN), i64::from(i32::MAX))? as i32;
            let dy =
                integer_in_range(map, "dy", None, i64::from(i32::MIN), i64::from(i32::MAX))? as i32;
            let start = Instant::now();
            let result = controller.mouse_move_relative(dx, dy);
            Ok(action_result(result, start))
        }
        "keyboard_type_text" => {
            let text = match map.get("text") {
                None | Some(Value::Null) => {
                    return Err(invalid("missing required parameter 'text'"))
                }
                Some(Value::String(text)) => text.clone(),
                Some(_) => return Err(invalid("parameter 'text' must be a string")),
            };
            let char_count = text.chars().count();
            if char_count == 0 {
                return Err(invalid("parameter 'text' must not be empty"));
            }
            if char_count > MAX_TYPE_TEXT_CHARS {
                return Err(invalid(format!(
                    "parameter 'text' must be at most {MAX_TYPE_TEXT_CHARS} characters"
                )));
            }
            let interval_ms = match map.get("interval_ms") {
                None | Some(Value::Null) => None,
                Some(_) => Some(bounded_u64(map, "interval_ms", Some(8), 0, 1000)?),
            };
            let request = TypeTextRequest { text, interval_ms };
            let start = Instant::now();
            let result = controller.keyboard_type_text(request);
            Ok(action_result(result, start))
        }
        "keyboard_press_key" => {
            let request = KeyPressRequest {
                key: required_str(map, "key")?,
                hold_ms: bounded_u64(map, "hold_ms", Some(0), 0, 5000)?,
                repeat: bounded_u64(map, "repeat", Some(1), 1, 20)? as u32,
            };
            let start = Instant::now();
            let result = controller.keyboard_press_key(request);
            Ok(action_result(result, start))
        }
        "keyboard_send_keys" => {
            let keys = match map.get("keys") {
                None | Some(Value::Null) => {
                    return Err(invalid("missing required parameter 'keys'"))
                }
                Some(Value::String(key)) => {
                    if key.trim().is_empty() {
                        return Err(invalid("parameter 'keys' must not be empty"));
                    }
                    vec![key.clone()]
                }
                Some(Value::Array(items)) => {
                    if items.is_empty() {
                        return Err(invalid("parameter 'keys' must not be empty"));
                    }
                    if items.len() > MAX_SEND_KEYS {
                        return Err(invalid(format!(
                            "parameter 'keys' must contain at most {MAX_SEND_KEYS} entries"
                        )));
                    }
                    let mut keys = Vec::with_capacity(items.len());
                    for (index, item) in items.iter().enumerate() {
                        match item {
                            Value::String(key) if !key.trim().is_empty() => keys.push(key.clone()),
                            Value::String(_) => {
                                return Err(invalid(format!(
                                    "parameter 'keys[{index}]' must not be empty"
                                )))
                            }
                            _ => {
                                return Err(invalid(format!(
                                    "parameter 'keys[{index}]' must be a string"
                                )))
                            }
                        }
                    }
                    keys
                }
                Some(_) => {
                    return Err(invalid(
                        "parameter 'keys' must be a string or an array of strings",
                    ))
                }
            };
            let hold_ms = bounded_u64(map, "hold_ms", Some(0), 0, 5000)?;
            let start = Instant::now();
            let result = controller.keyboard_send_keys(keys, hold_ms);
            Ok(action_result(result, start))
        }
        "keyboard_function_key" => {
            let key = required_str(map, "key")?.to_ascii_uppercase();
            if !matches!(
                key.as_str(),
                "F1" | "F2"
                    | "F3"
                    | "F4"
                    | "F5"
                    | "F6"
                    | "F7"
                    | "F8"
                    | "F9"
                    | "F10"
                    | "F11"
                    | "F12"
            ) {
                return Err(invalid("parameter 'key' must be a function key F1-F12"));
            }
            let hold_ms = bounded_u64(map, "hold_ms", Some(0), 0, 5000)?;
            let start = Instant::now();
            let result = controller.keyboard_function_key(key, hold_ms);
            Ok(action_result(result, start))
        }
        "keyboard_ctrl_alt_del" => {
            let start = Instant::now();
            let result = controller.keyboard_ctrl_alt_del();
            Ok(action_result(result, start))
        }
        "keyboard_key_down" => {
            let key = required_str(map, "key")?;
            let start = Instant::now();
            let result = controller.keyboard_key_down(key);
            Ok(action_result(result, start))
        }
        "keyboard_key_up" => {
            let key = required_str(map, "key")?;
            let start = Instant::now();
            let result = controller.keyboard_key_up(key);
            Ok(action_result(result, start))
        }
        "keyboard_release_all" => {
            let start = Instant::now();
            let result = controller.keyboard_release_all();
            Ok(action_result(result, start))
        }
        "keyboard_set_layout" => {
            let layout = required_str(map, "layout")?;
            let start = Instant::now();
            let result = controller.keyboard_set_layout(layout);
            Ok(action_result(result, start))
        }
        "usb_switch" => {
            let target = required_str(map, "target")?;
            let target = UsbTarget::parse(&target)
                .ok_or_else(|| invalid("parameter 'target' must be \"host\" or \"target\""))?;
            let start = Instant::now();
            let result = controller.usb_switch(target);
            Ok(action_result(result, start))
        }
        _ => Err(ToolCallError::UnknownTool(name.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::{FakeCall, FakeController, ScreenCapture, ToolError};
    use serde_json::json;

    fn call(
        controller: &mut FakeController,
        config: &ToolConfig,
        name: &str,
        arguments: Value,
    ) -> Result<ToolResult, ToolCallError> {
        call_tool(controller, config, name, &arguments)
    }

    #[test]
    fn tool_names_and_order_are_stable() {
        let config = ToolConfig::new();
        let definitions = config.definitions();
        let names: Vec<&str> = definitions
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "system_status",
                "capture_screen",
                "capture_last_image",
                "mouse_move_absolute",
                "mouse_click",
                "mouse_drag",
                "mouse_scroll",
                "mouse_move_relative",
                "keyboard_type_text",
                "keyboard_press_key",
                "keyboard_send_keys",
                "keyboard_function_key",
                "keyboard_ctrl_alt_del",
                "keyboard_key_down",
                "keyboard_key_up",
                "keyboard_release_all",
                "keyboard_set_layout",
            ]
        );
        for tool in config.definitions() {
            assert_eq!(tool["inputSchema"]["type"], "object");
            assert!(!tool["description"].as_str().unwrap().is_empty());
        }
        assert!(!config.allows("usb_switch"));
        let with_usb = ToolConfig::new().with_usb_tools(true);
        assert!(with_usb.allows("usb_switch"));
        assert_eq!(with_usb.definitions().len(), names.len() + 1);
    }

    #[test]
    fn whitelist_filters_list_and_calls() {
        let config = ToolConfig::new().with_allowed(["capture_screen", "system_status"]);
        let names: Vec<String> = config
            .definitions()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(names, vec!["system_status", "capture_screen"]);
        let mut fake = FakeController::new();
        assert_eq!(
            call(&mut fake, &config, "mouse_click", json!({})),
            Err(ToolCallError::UnknownTool("mouse_click".into()))
        );
        assert!(call(&mut fake, &config, "system_status", json!({})).is_ok());
    }

    #[test]
    fn system_status_wraps_ok_and_duration() {
        let mut fake = FakeController::new();
        let result = call(&mut fake, &ToolConfig::new(), "system_status", json!({})).unwrap();
        assert!(!result.is_error);
        let payload = result.first_json().unwrap();
        assert_eq!(payload["ok"], json!(true));
        assert_eq!(payload["session_state"], json!("ready"));
        assert!(payload["duration_ms"].is_u64());
        assert_eq!(fake.calls, vec![FakeCall::SystemStatus]);
    }

    #[test]
    fn capture_screen_passes_defaults_and_assembles_image_content() {
        let mut fake = FakeController::new();
        let result = call(&mut fake, &ToolConfig::new(), "capture_screen", json!({})).unwrap();
        assert!(!result.is_error);
        assert_eq!(result.content.len(), 2);
        match &result.content[0] {
            crate::controller::Content::Image { data, mime_type } => {
                assert_eq!(mime_type, "image/jpeg");
                assert_eq!(base64::decode(data).unwrap(), b"fake-jpg");
            }
            other => panic!("expected image content, got {other:?}"),
        }
        let metadata: Value = match &result.content[1] {
            crate::controller::Content::Text(text) => serde_json::from_str(text).unwrap(),
            other => panic!("expected text metadata, got {other:?}"),
        };
        assert_eq!(metadata["ok"], json!(true));
        assert_eq!(metadata["video_width"], json!(1920));
        assert_eq!(metadata["video_height"], json!(1080));
        assert_eq!(metadata["image_width"], json!(1920));
        assert_eq!(metadata["image_height"], json!(1080));
        assert_eq!(metadata["scale"], json!(1.0));
        assert_eq!(metadata["sequence"], json!(42));
        assert_eq!(metadata["age_ms"], json!(12));
        assert_eq!(metadata["format"], json!("jpeg"));
        assert_eq!(metadata["saved_path"], Value::Null);
        let expected = CaptureRequest::default();
        assert_eq!(fake.calls, vec![FakeCall::CaptureScreen(expected)]);
    }

    #[test]
    fn capture_screen_validates_parameters_and_passes_options() {
        let mut fake = FakeController::new();
        let result = call(
            &mut fake,
            &ToolConfig::new(),
            "capture_screen",
            json!({
                "format": "png",
                "quality": 100,
                "region": {"x": 10, "y": 20, "width": 300, "height": 200},
                "max_width": 640,
                "fresh": false,
                "timeout_ms": 50,
                "save": true
            }),
        )
        .unwrap();
        let metadata = result
            .content
            .iter()
            .find_map(|content| match content {
                crate::controller::Content::Text(text) => serde_json::from_str::<Value>(text).ok(),
                _ => None,
            })
            .unwrap();
        assert_eq!(metadata["format"], json!("png"));
        assert_eq!(metadata["image_width"], json!(640));
        assert_eq!(metadata["image_height"], json!(360));
        assert_eq!(metadata["scale"], json!(0.3333));
        assert_eq!(metadata["saved_path"], json!("/tmp/openterface/fake.png"));
        assert_eq!(
            fake.calls,
            vec![FakeCall::CaptureScreen(CaptureRequest {
                format: ImageFormat::Png,
                quality: 100,
                region: Some(Region {
                    x: 10,
                    y: 20,
                    width: 300,
                    height: 200
                }),
                max_width: Some(640),
                fresh: false,
                timeout_ms: 50,
                save: true,
            })]
        );

        for (arguments, needle) in [
            (json!({"format": "gif"}), "format"),
            (json!({"quality": 0}), "quality"),
            (json!({"quality": 101}), "quality"),
            (json!({"quality": 50.5}), "quality"),
            (json!({"max_width": 100}), "max_width"),
            (json!({"max_width": 8192}), "max_width"),
            (
                json!({"region": {"x": 0, "y": 0, "width": 0, "height": 10}}),
                "region.width",
            ),
            (
                json!({"region": {"x": 0, "y": 0, "width": 10}}),
                "region.height",
            ),
            (json!({"fresh": "yes"}), "fresh"),
            (json!({"timeout_ms": 0}), "timeout_ms"),
            (json!({"save": 1}), "save"),
        ] {
            let error =
                call(&mut fake, &ToolConfig::new(), "capture_screen", arguments).unwrap_err();
            match error {
                ToolCallError::InvalidParams(message) => {
                    assert!(message.contains(needle), "{message} missing {needle}")
                }
                other => panic!("expected invalid params, got {other:?}"),
            }
        }
    }

    #[test]
    fn capture_screen_backend_error_and_timeout_are_tool_errors() {
        let mut fake = FakeController::new();
        fake.action_error = None;
        fake.screen = Some(Err(ToolError::frame_timeout(
            "no fresh frame within 1500 ms",
        )));
        let result = call(
            &mut fake,
            &ToolConfig::new(),
            "capture_screen",
            json!({"timeout_ms": 1500}),
        )
        .unwrap();
        assert!(result.is_error);
        assert_eq!(result.content.len(), 1);
        let payload = result.first_json().unwrap();
        assert_eq!(payload["ok"], json!(false));
        assert_eq!(payload["error"]["code"], json!("frame_timeout"));
        assert!(payload["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no fresh frame"));
        assert!(payload.get("image").is_none());
    }

    #[test]
    fn capture_last_image_returns_image_and_path() {
        let mut fake = FakeController::new();
        let result = call(
            &mut fake,
            &ToolConfig::new(),
            "capture_last_image",
            json!({}),
        )
        .unwrap();
        assert!(!result.is_error);
        assert_eq!(result.content.len(), 2);
        match &result.content[0] {
            crate::controller::Content::Image { data, mime_type } => {
                assert_eq!(mime_type, "image/png");
                assert_eq!(base64::decode(data).unwrap(), b"fake-last-png");
            }
            other => panic!("expected image content, got {other:?}"),
        }
        let metadata: Value = match &result.content[1] {
            crate::controller::Content::Text(text) => serde_json::from_str(text).unwrap(),
            other => panic!("expected text metadata, got {other:?}"),
        };
        assert_eq!(metadata["path"], json!("/tmp/openterface/last.png"));
        assert_eq!(metadata["width"], json!(640));
        assert_eq!(metadata["height"], json!(480));

        let mut fake = FakeController::new();
        fake.last_image = Some(Err(ToolError::no_saved_image("no saved screenshot")));
        let result = call(
            &mut fake,
            &ToolConfig::new(),
            "capture_last_image",
            json!({}),
        )
        .unwrap();
        assert!(result.is_error);
        assert_eq!(
            result.first_json().unwrap()["error"]["code"],
            json!("no_saved_image")
        );
        assert!(call(
            &mut fake,
            &ToolConfig::new(),
            "capture_last_image",
            json!({"format": "bmp"})
        )
        .is_err());
    }

    #[test]
    fn mouse_tools_validate_and_forward_arguments() {
        let mut fake = FakeController::new();
        let result = call(
            &mut fake,
            &ToolConfig::new(),
            "mouse_move_absolute",
            json!({"x": 100, "y": 200}),
        )
        .unwrap();
        assert_eq!(result.first_json().unwrap()["ok"], json!(true));
        assert!(result.first_json().unwrap()["duration_ms"].is_u64());
        assert_eq!(
            fake.calls.last(),
            Some(&FakeCall::MouseMoveAbsolute {
                x: 100,
                y: 200,
                space: CoordinateSpace::Pixels
            })
        );

        call(
            &mut fake,
            &ToolConfig::new(),
            "mouse_click",
            json!({"x": 10, "y": 20, "button": "right", "count": 2, "space": "normalized"}),
        )
        .unwrap();
        assert_eq!(
            fake.calls.last(),
            Some(&FakeCall::MouseClick(MouseClickRequest {
                x: Some(10),
                y: Some(20),
                button: MouseButtonName::Right,
                count: 2,
                interval_ms: 80,
                hold_ms: 30,
                space: CoordinateSpace::Normalized
            }))
        );

        call(
            &mut fake,
            &ToolConfig::new(),
            "mouse_drag",
            json!({"from_x": 0, "from_y": 0, "to_x": 50, "to_y": 60, "steps": 4, "duration_ms": 100}),
        )
        .unwrap();
        assert_eq!(
            fake.calls.last(),
            Some(&FakeCall::MouseDrag(MouseDragRequest {
                from_x: 0,
                from_y: 0,
                to_x: 50,
                to_y: 60,
                button: MouseButtonName::Left,
                steps: 4,
                duration_ms: 100,
                space: CoordinateSpace::Pixels
            }))
        );

        call(
            &mut fake,
            &ToolConfig::new(),
            "mouse_scroll",
            json!({"direction": "down", "lines": 5}),
        )
        .unwrap();
        assert_eq!(
            fake.calls.last(),
            Some(&FakeCall::MouseScroll(MouseScrollRequest {
                direction: ScrollDirection::Down,
                lines: 5,
                x: None,
                y: None,
                space: CoordinateSpace::Pixels
            }))
        );

        call(
            &mut fake,
            &ToolConfig::new(),
            "mouse_move_relative",
            json!({"dx": -12, "dy": 34}),
        )
        .unwrap();
        assert_eq!(
            fake.calls.last(),
            Some(&FakeCall::MouseMoveRelative { dx: -12, dy: 34 })
        );

        for (tool, arguments) in [
            ("mouse_move_absolute", json!({"x": 1})),
            ("mouse_move_absolute", json!({"x": "1", "y": 2})),
            ("mouse_click", json!({"x": 1})),
            ("mouse_click", json!({"button": "thumb"})),
            ("mouse_click", json!({"count": 4})),
            ("mouse_drag", json!({"from_x": 0, "from_y": 0, "to_x": 1})),
            (
                "mouse_drag",
                json!({"from_x": 0, "from_y": 0, "to_x": 1, "to_y": 1, "steps": 0}),
            ),
            ("mouse_scroll", json!({})),
            ("mouse_scroll", json!({"direction": "left"})),
            ("mouse_scroll", json!({"direction": "up", "lines": 51})),
            ("mouse_scroll", json!({"direction": "up", "x": 1})),
            ("mouse_move_relative", json!({"dx": 200000000000i64})),
        ] {
            assert!(
                matches!(
                    call(&mut fake, &ToolConfig::new(), tool, arguments),
                    Err(ToolCallError::InvalidParams(_))
                ),
                "{tool} should reject bad arguments"
            );
        }
    }

    #[test]
    fn keyboard_tools_validate_and_forward_arguments() {
        let mut fake = FakeController::new();
        call(
            &mut fake,
            &ToolConfig::new(),
            "keyboard_type_text",
            json!({"text": "hello"}),
        )
        .unwrap();
        assert_eq!(
            fake.calls.last(),
            Some(&FakeCall::TypeText(TypeTextRequest {
                text: "hello".into(),
                interval_ms: None
            }))
        );
        call(
            &mut fake,
            &ToolConfig::new(),
            "keyboard_type_text",
            json!({"text": "a\nb", "interval_ms": 20}),
        )
        .unwrap();
        assert_eq!(
            fake.calls.last(),
            Some(&FakeCall::TypeText(TypeTextRequest {
                text: "a\nb".into(),
                interval_ms: Some(20)
            }))
        );

        call(
            &mut fake,
            &ToolConfig::new(),
            "keyboard_press_key",
            json!({"key": "ctrl+c", "hold_ms": 25, "repeat": 3}),
        )
        .unwrap();
        assert_eq!(
            fake.calls.last(),
            Some(&FakeCall::PressKey(KeyPressRequest {
                key: "ctrl+c".into(),
                hold_ms: 25,
                repeat: 3
            }))
        );

        call(
            &mut fake,
            &ToolConfig::new(),
            "keyboard_send_keys",
            json!({"keys": ["ctrl+a", "ctrl+c"]}),
        )
        .unwrap();
        assert_eq!(
            fake.calls.last(),
            Some(&FakeCall::SendKeys {
                keys: vec!["ctrl+a".into(), "ctrl+c".into()],
                hold_ms: 0
            })
        );

        call(
            &mut fake,
            &ToolConfig::new(),
            "keyboard_function_key",
            json!({"key": "f5"}),
        )
        .unwrap();
        assert_eq!(
            fake.calls.last(),
            Some(&FakeCall::FunctionKey {
                key: "F5".into(),
                hold_ms: 0
            })
        );

        call(
            &mut fake,
            &ToolConfig::new(),
            "keyboard_ctrl_alt_del",
            json!({}),
        )
        .unwrap();
        assert_eq!(fake.calls.last(), Some(&FakeCall::CtrlAltDel));

        call(
            &mut fake,
            &ToolConfig::new(),
            "keyboard_key_down",
            json!({"key": "shift"}),
        )
        .unwrap();
        assert_eq!(fake.calls.last(), Some(&FakeCall::KeyDown("shift".into())));

        call(
            &mut fake,
            &ToolConfig::new(),
            "keyboard_key_up",
            json!({"key": "shift"}),
        )
        .unwrap();
        assert_eq!(fake.calls.last(), Some(&FakeCall::KeyUp("shift".into())));

        call(
            &mut fake,
            &ToolConfig::new(),
            "keyboard_release_all",
            json!({}),
        )
        .unwrap();
        assert_eq!(fake.calls.last(), Some(&FakeCall::ReleaseAll));

        call(
            &mut fake,
            &ToolConfig::new(),
            "keyboard_set_layout",
            json!({"layout": "qwertz_de"}),
        )
        .unwrap();
        assert_eq!(
            fake.calls.last(),
            Some(&FakeCall::SetLayout("qwertz_de".into()))
        );

        for (tool, arguments) in [
            ("keyboard_type_text", json!({"text": ""})),
            (
                "keyboard_type_text",
                json!({"text": "a".repeat(MAX_TYPE_TEXT_CHARS + 1)}),
            ),
            ("keyboard_type_text", json!({"text": 5})),
            (
                "keyboard_type_text",
                json!({"text": "a", "interval_ms": 5000}),
            ),
            ("keyboard_press_key", json!({})),
            ("keyboard_press_key", json!({"key": "   "})),
            ("keyboard_press_key", json!({"key": "a", "repeat": 21})),
            ("keyboard_send_keys", json!({})),
            ("keyboard_send_keys", json!({"keys": []})),
            ("keyboard_send_keys", json!({"keys": ["ctrl+a", 5]})),
            ("keyboard_function_key", json!({"key": "F13"})),
            ("keyboard_key_down", json!({})),
            ("keyboard_key_up", json!({"key": ""})),
            ("keyboard_set_layout", json!({})),
        ] {
            assert!(
                matches!(
                    call(&mut fake, &ToolConfig::new(), tool, arguments),
                    Err(ToolCallError::InvalidParams(_))
                ),
                "{tool} should reject bad arguments"
            );
        }
        // Exactly the maximum text length is accepted.
        assert!(call(
            &mut fake,
            &ToolConfig::new(),
            "keyboard_type_text",
            json!({"text": "a".repeat(MAX_TYPE_TEXT_CHARS)})
        )
        .is_ok());
    }

    #[test]
    fn controller_errors_become_is_error_results() {
        let mut fake = FakeController::new();
        fake.action_error = Some(
            ToolError::new("invalid_key", "unknown key: nope").with_details(json!({"key": "nope"})),
        );
        let result = call(
            &mut fake,
            &ToolConfig::new(),
            "keyboard_press_key",
            json!({"key": "nope"}),
        )
        .unwrap();
        assert!(result.is_error);
        let payload = result.first_json().unwrap();
        assert_eq!(payload["ok"], json!(false));
        assert_eq!(payload["error"]["code"], json!("invalid_key"));
        assert_eq!(payload["error"]["details"]["key"], json!("nope"));
    }

    #[test]
    fn usb_switch_requires_opt_in() {
        let mut fake = FakeController::new();
        let error = call(
            &mut fake,
            &ToolConfig::new(),
            "usb_switch",
            json!({"target": "host"}),
        )
        .unwrap_err();
        assert_eq!(error, ToolCallError::UnknownTool("usb_switch".into()));
        let config = ToolConfig::new().with_usb_tools(true);
        call(
            &mut fake,
            &config,
            "usb_switch",
            json!({"target": "target"}),
        )
        .unwrap();
        assert_eq!(
            fake.calls.last(),
            Some(&FakeCall::UsbSwitch(UsbTarget::Target))
        );
        assert!(call(&mut fake, &config, "usb_switch", json!({"target": "both"})).is_err());
    }

    #[test]
    fn unknown_tool_and_non_object_arguments_are_invalid_params() {
        let mut fake = FakeController::new();
        let error = call(&mut fake, &ToolConfig::new(), "does_not_exist", json!({})).unwrap_err();
        assert_eq!(error, ToolCallError::UnknownTool("does_not_exist".into()));
        assert!(matches!(
            call(&mut fake, &ToolConfig::new(), "system_status", json!([])),
            Err(ToolCallError::InvalidParams(_))
        ));
    }

    #[test]
    fn custom_capture_mime_and_bytes_are_encoded() {
        let mut fake = FakeController::new();
        fake.screen = Some(Ok(ScreenCapture {
            bytes: vec![0, 1, 2, 3],
            mime: "image/jpeg".into(),
            format: ImageFormat::Jpeg,
            video_width: 800,
            video_height: 600,
            image_width: 800,
            image_height: 600,
            sequence: 7,
            age_ms: 3,
            saved_path: None,
        }));
        let result = call(&mut fake, &ToolConfig::new(), "capture_screen", json!({})).unwrap();
        match &result.content[0] {
            crate::controller::Content::Image { data, mime_type } => {
                assert_eq!(data, "AAECAw==");
                assert_eq!(mime_type, "image/jpeg");
            }
            other => panic!("unexpected content {other:?}"),
        }
    }
}
