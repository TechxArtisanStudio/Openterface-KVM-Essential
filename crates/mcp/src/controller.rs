//! Controller boundary between the MCP protocol crate and the KVM host.
//!
//! The app crate implements [`KvmController`] on top of the headless or GUI
//! host; tests and protocol golden tests use [`FakeController`].

use serde_json::{json, Value};

/// Screenshot image encodings offered by the MCP tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageFormat {
    Jpeg,
    Png,
}

impl ImageFormat {
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "jpeg" | "jpg" => Some(Self::Jpeg),
            "png" => Some(Self::Png),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Jpeg => "jpeg",
            Self::Png => "png",
        }
    }

    pub fn mime(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
        }
    }

    pub fn from_mime(mime: &str) -> Option<Self> {
        match mime.to_ascii_lowercase().as_str() {
            "image/jpeg" | "image/jpg" => Some(Self::Jpeg),
            "image/png" => Some(Self::Png),
            _ => None,
        }
    }
}

/// Coordinate convention for mouse tools: video pixels (default) or the
/// 0..=4096 normalized range used by the Qt tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoordinateSpace {
    Pixels,
    Normalized,
}

impl CoordinateSpace {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pixels" => Some(Self::Pixels),
            "normalized" => Some(Self::Normalized),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Pixels => "pixels",
            Self::Normalized => "normalized",
        }
    }
}

/// Mouse button name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButtonName {
    Left,
    Right,
    Middle,
}

impl MouseButtonName {
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            "middle" => Some(Self::Middle),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Middle => "middle",
        }
    }
}

/// Scroll direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollDirection {
    Up,
    Down,
}

impl ScrollDirection {
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "up" => Some(Self::Up),
            "down" => Some(Self::Down),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::Down => "down",
        }
    }
}

/// USB host/target role switch target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbTarget {
    Host,
    Target,
}

impl UsbTarget {
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "host" => Some(Self::Host),
            "target" => Some(Self::Target),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Target => "target",
        }
    }
}

/// Crop rectangle in source video pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Validated parameters for `capture_screen`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureRequest {
    pub format: ImageFormat,
    pub quality: u8,
    pub region: Option<Region>,
    pub max_width: Option<u32>,
    pub fresh: bool,
    pub timeout_ms: u64,
    pub save: bool,
}

impl Default for CaptureRequest {
    fn default() -> Self {
        Self {
            format: ImageFormat::Jpeg,
            quality: 85,
            region: None,
            max_width: None,
            fresh: true,
            timeout_ms: 1500,
            save: false,
        }
    }
}

/// One encoded screenshot returned by the controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenCapture {
    pub bytes: Vec<u8>,
    pub mime: String,
    pub format: ImageFormat,
    pub video_width: u32,
    pub video_height: u32,
    pub image_width: u32,
    pub image_height: u32,
    pub sequence: u64,
    pub age_ms: u64,
    pub saved_path: Option<String>,
}

/// Most recently saved screenshot returned by `capture_last_image`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedImage {
    pub bytes: Vec<u8>,
    pub mime: String,
    pub format: ImageFormat,
    pub width: u32,
    pub height: u32,
    pub path: String,
}

/// Validated parameters for `mouse_click`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MouseClickRequest {
    pub x: Option<i64>,
    pub y: Option<i64>,
    pub button: MouseButtonName,
    pub count: u32,
    pub interval_ms: u64,
    pub hold_ms: u64,
    pub space: CoordinateSpace,
}

/// Validated parameters for `mouse_drag`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MouseDragRequest {
    pub from_x: i64,
    pub from_y: i64,
    pub to_x: i64,
    pub to_y: i64,
    pub button: MouseButtonName,
    pub steps: u32,
    pub duration_ms: u64,
    pub space: CoordinateSpace,
}

/// Validated parameters for `mouse_scroll`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MouseScrollRequest {
    pub direction: ScrollDirection,
    pub lines: u32,
    pub x: Option<i64>,
    pub y: Option<i64>,
    pub space: CoordinateSpace,
}

/// Validated parameters for `keyboard_type_text`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeTextRequest {
    pub text: String,
    pub interval_ms: Option<u64>,
}

/// Validated parameters for `keyboard_press_key`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyPressRequest {
    pub key: String,
    pub hold_ms: u64,
    pub repeat: u32,
}

/// Tool-level error returned by the controller; surfaces as an MCP result
/// with `isError: true` and a JSON payload `{"ok":false,"error":{...}}`.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolError {
    pub code: String,
    pub message: String,
    pub details: Option<Value>,
}

impl ToolError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: None,
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn backend(message: impl Into<String>) -> Self {
        Self::new("backend_error", message)
    }

    pub fn not_ready(message: impl Into<String>) -> Self {
        Self::new("not_ready", message)
    }

    pub fn frame_timeout(message: impl Into<String>) -> Self {
        Self::new("frame_timeout", message)
    }

    pub fn no_saved_image(message: impl Into<String>) -> Self {
        Self::new("no_saved_image", message)
    }

    pub fn invalid_key(message: impl Into<String>) -> Self {
        Self::new("invalid_key", message)
    }

    pub fn to_json(&self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("code".into(), Value::String(self.code.clone()));
        object.insert("message".into(), Value::String(self.message.clone()));
        if let Some(details) = &self.details {
            object.insert("details".into(), details.clone());
        }
        Value::Object(object)
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ToolError {}

/// One entry of an MCP `tools/call` result `content` array.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    Text(String),
    Image { data: String, mime_type: String },
}

impl Content {
    pub fn to_json(&self) -> Value {
        match self {
            Content::Text(text) => json!({"type": "text", "text": text}),
            Content::Image { data, mime_type } => {
                json!({"type": "image", "data": data, "mimeType": mime_type})
            }
        }
    }
}

/// Result returned by the protocol layer for `tools/call`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolResult {
    pub content: Vec<Content>,
    pub is_error: bool,
}

impl ToolResult {
    pub fn text(value: &Value) -> Self {
        Self {
            content: vec![Content::Text(value.to_string())],
            is_error: false,
        }
    }

    pub fn text_error(value: &Value) -> Self {
        Self {
            content: vec![Content::Text(value.to_string())],
            is_error: true,
        }
    }

    pub fn to_json(&self) -> Value {
        let content: Vec<Value> = self.content.iter().map(Content::to_json).collect();
        json!({"content": content, "isError": self.is_error})
    }

    /// Parse the first text content back as JSON (convenience for tests and
    /// clients).
    pub fn first_json(&self) -> Option<Value> {
        match self.content.first()? {
            Content::Text(text) => serde_json::from_str(text).ok(),
            Content::Image { .. } => None,
        }
    }
}

/// Operations the MCP tools perform against the KVM host.
///
/// Action methods return a JSON object of result fields; the protocol layer
/// adds `ok` and `duration_ms`. Screenshot tools return structured payloads so
/// the protocol layer can assemble image content.
pub trait KvmController: Send {
    fn system_status(&mut self) -> Value;
    fn capture_screen(&mut self, request: CaptureRequest) -> Result<ScreenCapture, ToolError>;
    fn capture_last_image(&mut self, format: Option<ImageFormat>) -> Result<SavedImage, ToolError>;
    fn mouse_move_absolute(
        &mut self,
        x: i64,
        y: i64,
        space: CoordinateSpace,
    ) -> Result<Value, ToolError>;
    fn mouse_click(&mut self, request: MouseClickRequest) -> Result<Value, ToolError>;
    fn mouse_drag(&mut self, request: MouseDragRequest) -> Result<Value, ToolError>;
    fn mouse_scroll(&mut self, request: MouseScrollRequest) -> Result<Value, ToolError>;
    fn mouse_move_relative(&mut self, dx: i32, dy: i32) -> Result<Value, ToolError>;
    fn keyboard_type_text(&mut self, request: TypeTextRequest) -> Result<Value, ToolError>;
    fn keyboard_press_key(&mut self, request: KeyPressRequest) -> Result<Value, ToolError>;
    fn keyboard_send_keys(&mut self, keys: Vec<String>, hold_ms: u64) -> Result<Value, ToolError>;
    fn keyboard_function_key(&mut self, key: String, hold_ms: u64) -> Result<Value, ToolError>;
    fn keyboard_ctrl_alt_del(&mut self) -> Result<Value, ToolError>;
    fn keyboard_key_down(&mut self, key: String) -> Result<Value, ToolError>;
    fn keyboard_key_up(&mut self, key: String) -> Result<Value, ToolError>;
    fn keyboard_release_all(&mut self) -> Result<Value, ToolError>;
    fn keyboard_set_layout(&mut self, layout: String) -> Result<Value, ToolError>;
    fn usb_switch(&mut self, target: UsbTarget) -> Result<Value, ToolError>;
}

/// Recorded call made to [`FakeController`].
#[derive(Debug, Clone, PartialEq)]
pub enum FakeCall {
    SystemStatus,
    CaptureScreen(CaptureRequest),
    CaptureLastImage(Option<ImageFormat>),
    MouseMoveAbsolute {
        x: i64,
        y: i64,
        space: CoordinateSpace,
    },
    MouseClick(MouseClickRequest),
    MouseDrag(MouseDragRequest),
    MouseScroll(MouseScrollRequest),
    MouseMoveRelative {
        dx: i32,
        dy: i32,
    },
    TypeText(TypeTextRequest),
    PressKey(KeyPressRequest),
    SendKeys {
        keys: Vec<String>,
        hold_ms: u64,
    },
    FunctionKey {
        key: String,
        hold_ms: u64,
    },
    CtrlAltDel,
    KeyDown(String),
    KeyUp(String),
    ReleaseAll,
    SetLayout(String),
    UsbSwitch(UsbTarget),
}

/// In-memory controller for protocol and transport tests.
#[derive(Debug, Clone)]
pub struct FakeController {
    pub calls: Vec<FakeCall>,
    pub status: Value,
    pub screen: Option<Result<ScreenCapture, ToolError>>,
    pub last_image: Option<Result<SavedImage, ToolError>>,
    pub action_result: Value,
    pub action_error: Option<ToolError>,
}

impl Default for FakeController {
    fn default() -> Self {
        Self {
            calls: Vec::new(),
            status: json!({"session_state": "ready", "device": "fake"}),
            screen: None,
            last_image: None,
            action_result: json!({"packets": 1}),
            action_error: None,
        }
    }
}

impl FakeController {
    pub fn new() -> Self {
        Self::default()
    }

    fn action(&mut self, call: FakeCall) -> Result<Value, ToolError> {
        self.calls.push(call);
        if let Some(error) = &self.action_error {
            return Err(error.clone());
        }
        Ok(self.action_result.clone())
    }

    fn default_screen(request: &CaptureRequest) -> ScreenCapture {
        let bytes = format!("fake-{}", request.format.extension()).into_bytes();
        let image_width = request.max_width.unwrap_or(1920).min(1920);
        let image_height = (image_width * 1080 / 1920).max(1);
        ScreenCapture {
            bytes,
            mime: request.format.mime().to_string(),
            format: request.format,
            video_width: 1920,
            video_height: 1080,
            image_width,
            image_height,
            sequence: 42,
            age_ms: 12,
            saved_path: request
                .save
                .then(|| format!("/tmp/openterface/fake.{}", request.format.extension())),
        }
    }

    fn default_last_image() -> SavedImage {
        SavedImage {
            bytes: b"fake-last-png".to_vec(),
            mime: "image/png".to_string(),
            format: ImageFormat::Png,
            width: 640,
            height: 480,
            path: "/tmp/openterface/last.png".to_string(),
        }
    }
}

impl KvmController for FakeController {
    fn system_status(&mut self) -> Value {
        self.calls.push(FakeCall::SystemStatus);
        self.status.clone()
    }

    fn capture_screen(&mut self, request: CaptureRequest) -> Result<ScreenCapture, ToolError> {
        let default = Self::default_screen(&request);
        self.calls.push(FakeCall::CaptureScreen(request));
        match &self.screen {
            Some(result) => result.clone(),
            None => Ok(default),
        }
    }

    fn capture_last_image(&mut self, format: Option<ImageFormat>) -> Result<SavedImage, ToolError> {
        self.calls.push(FakeCall::CaptureLastImage(format));
        match &self.last_image {
            Some(result) => result.clone(),
            None => Ok(Self::default_last_image()),
        }
    }

    fn mouse_move_absolute(
        &mut self,
        x: i64,
        y: i64,
        space: CoordinateSpace,
    ) -> Result<Value, ToolError> {
        self.action(FakeCall::MouseMoveAbsolute { x, y, space })
    }

    fn mouse_click(&mut self, request: MouseClickRequest) -> Result<Value, ToolError> {
        self.action(FakeCall::MouseClick(request))
    }

    fn mouse_drag(&mut self, request: MouseDragRequest) -> Result<Value, ToolError> {
        self.action(FakeCall::MouseDrag(request))
    }

    fn mouse_scroll(&mut self, request: MouseScrollRequest) -> Result<Value, ToolError> {
        self.action(FakeCall::MouseScroll(request))
    }

    fn mouse_move_relative(&mut self, dx: i32, dy: i32) -> Result<Value, ToolError> {
        self.action(FakeCall::MouseMoveRelative { dx, dy })
    }

    fn keyboard_type_text(&mut self, request: TypeTextRequest) -> Result<Value, ToolError> {
        self.action(FakeCall::TypeText(request))
    }

    fn keyboard_press_key(&mut self, request: KeyPressRequest) -> Result<Value, ToolError> {
        self.action(FakeCall::PressKey(request))
    }

    fn keyboard_send_keys(&mut self, keys: Vec<String>, hold_ms: u64) -> Result<Value, ToolError> {
        self.action(FakeCall::SendKeys { keys, hold_ms })
    }

    fn keyboard_function_key(&mut self, key: String, hold_ms: u64) -> Result<Value, ToolError> {
        self.action(FakeCall::FunctionKey { key, hold_ms })
    }

    fn keyboard_ctrl_alt_del(&mut self) -> Result<Value, ToolError> {
        self.action(FakeCall::CtrlAltDel)
    }

    fn keyboard_key_down(&mut self, key: String) -> Result<Value, ToolError> {
        self.action(FakeCall::KeyDown(key))
    }

    fn keyboard_key_up(&mut self, key: String) -> Result<Value, ToolError> {
        self.action(FakeCall::KeyUp(key))
    }

    fn keyboard_release_all(&mut self) -> Result<Value, ToolError> {
        self.action(FakeCall::ReleaseAll)
    }

    fn keyboard_set_layout(&mut self, layout: String) -> Result<Value, ToolError> {
        self.action(FakeCall::SetLayout(layout))
    }

    fn usb_switch(&mut self, target: UsbTarget) -> Result<Value, ToolError> {
        self.action(FakeCall::UsbSwitch(target))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_enum_names_case_insensitively() {
        assert_eq!(ImageFormat::parse("JPEG"), Some(ImageFormat::Jpeg));
        assert_eq!(ImageFormat::parse("jpg"), Some(ImageFormat::Jpeg));
        assert_eq!(ImageFormat::parse("png"), Some(ImageFormat::Png));
        assert_eq!(ImageFormat::parse("gif"), None);
        assert_eq!(ImageFormat::from_mime("image/png"), Some(ImageFormat::Png));
        assert_eq!(ImageFormat::Jpeg.mime(), "image/jpeg");
        assert_eq!(ImageFormat::Png.extension(), "png");
        assert_eq!(
            CoordinateSpace::parse("normalized"),
            Some(CoordinateSpace::Normalized)
        );
        assert_eq!(
            MouseButtonName::parse("RIGHT"),
            Some(MouseButtonName::Right)
        );
        assert_eq!(ScrollDirection::parse("down"), Some(ScrollDirection::Down));
        assert_eq!(UsbTarget::parse("Target"), Some(UsbTarget::Target));
    }

    #[test]
    fn tool_result_json_shape_and_first_json() {
        let result = ToolResult::text(&json!({"ok": true}));
        assert_eq!(
            result.to_json(),
            json!({
                "content": [{"type": "text", "text": "{\"ok\":true}"}],
                "isError": false
            })
        );
        assert_eq!(result.first_json(), Some(json!({"ok": true})));
        let error = ToolResult::text_error(&json!({"ok": false}));
        assert!(error.is_error);
        assert_eq!(error.to_json()["isError"], json!(true));
    }

    #[test]
    fn fake_controller_records_calls_and_returns_configured_values() {
        let mut fake = FakeController::new();
        assert_eq!(
            fake.system_status(),
            json!({"session_state": "ready", "device": "fake"})
        );
        let capture = fake.capture_screen(CaptureRequest::default()).unwrap();
        assert_eq!(capture.mime, "image/jpeg");
        assert_eq!(capture.bytes, b"fake-jpg");
        assert!(fake.calls.contains(&FakeCall::SystemStatus));
        fake.action_error = Some(ToolError::backend("boom"));
        let error = fake.mouse_scroll(MouseScrollRequest {
            direction: ScrollDirection::Up,
            lines: 3,
            x: None,
            y: None,
            space: CoordinateSpace::Pixels,
        });
        assert_eq!(error.unwrap_err().code, "backend_error");
    }
}
