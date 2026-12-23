//! Keyboard-layout completeness test driven through the MCP protocol.
//!
//! Starts a real [`McpServer`] with a [`KvmController`] backed by the
//! `openterface-kvm-essential-input` layout engine and `PasteJob` report
//! generator. For every built-in target layout the test calls
//! `keyboard_set_layout`, then `keyboard_type_text` with all printable ASCII
//! plus every character in that layout's `char_mapping` / `unicode_map`, and
//! verifies:
//!
//! - every character is accepted (no skipped / unsupported characters);
//! - the generated keyboard reports match `steps_for_char` in order
//!   (usage + Shift/AltGr modifier bits), including dead-key multi-step
//!   sequences;
//! - every key press is followed by a full release report;
//! - an unknown layout returns an MCP tool error and leaves the active layout
//!   unchanged.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use openterface_kvm_essential_input::{
    plan_text, KeyboardLayout, LayoutCatalog, PASTE_KEY_GAP, PASTE_KEY_HOLD,
};
use openterface_kvm_essential_mcp::controller::{
    CaptureRequest, CoordinateSpace, ImageFormat, KeyPressRequest, KvmController,
    MouseClickRequest, MouseDragRequest, MouseScrollRequest, SavedImage, ScreenCapture, ToolError,
    TypeTextRequest, UsbTarget,
};
use openterface_kvm_essential_mcp::protocol::McpServer;
use serde_json::{json, Value};

#[derive(Debug, Default)]
struct TypedRun {
    layout: String,
    presses: Vec<(u8, u8)>,
    releases: usize,
    packets: usize,
}

#[derive(Debug, Default)]
struct Trace {
    layout: String,
    runs: Vec<TypedRun>,
}

struct LayoutController {
    catalog: LayoutCatalog,
    current: KeyboardLayout,
    trace: Arc<Mutex<Trace>>,
}

impl LayoutController {
    fn new() -> (Self, Arc<Mutex<Trace>>) {
        let catalog = LayoutCatalog::builtin();
        let current = catalog.default_layout().clone();
        let trace = Arc::new(Mutex::new(Trace {
            layout: current.id.clone(),
            runs: Vec::new(),
        }));
        (
            Self {
                catalog,
                current,
                trace: Arc::clone(&trace),
            },
            trace,
        )
    }

    fn unsupported<T>(tool: &str) -> Result<T, ToolError> {
        Err(ToolError::new(
            "not_supported",
            format!("{tool} is not used by the keyboard layout test controller"),
        ))
    }
}

impl KvmController for LayoutController {
    fn system_status(&mut self) -> Value {
        json!({
            "session_state": "ready",
            "keyboard_layout_id": self.current.id,
            "keyboard_layout_name": self.current.name,
        })
    }

    fn capture_screen(&mut self, _request: CaptureRequest) -> Result<ScreenCapture, ToolError> {
        Self::unsupported("capture_screen")
    }

    fn capture_last_image(
        &mut self,
        _format: Option<ImageFormat>,
    ) -> Result<SavedImage, ToolError> {
        Self::unsupported("capture_last_image")
    }

    fn mouse_move_absolute(
        &mut self,
        _x: i64,
        _y: i64,
        _space: CoordinateSpace,
    ) -> Result<Value, ToolError> {
        Self::unsupported("mouse_move_absolute")
    }

    fn mouse_click(&mut self, _request: MouseClickRequest) -> Result<Value, ToolError> {
        Self::unsupported("mouse_click")
    }

    fn mouse_drag(&mut self, _request: MouseDragRequest) -> Result<Value, ToolError> {
        Self::unsupported("mouse_drag")
    }

    fn mouse_scroll(&mut self, _request: MouseScrollRequest) -> Result<Value, ToolError> {
        Self::unsupported("mouse_scroll")
    }

    fn mouse_move_relative(&mut self, _dx: i32, _dy: i32) -> Result<Value, ToolError> {
        Self::unsupported("mouse_move_relative")
    }

    fn keyboard_type_text(&mut self, request: TypeTextRequest) -> Result<Value, ToolError> {
        let mut plan = plan_text(&request.text, &self.current, 0, Instant::now());
        let total_steps = plan.job.progress().total_steps;
        let mut packets = Vec::new();
        let mut now = Instant::now();
        let mut guard = 0usize;
        while !plan.job.is_finished() {
            guard += 1;
            assert!(guard < 2_000_000, "paste job did not finish");
            if let Some(packet) = plan.job.poll(now) {
                packets.push(packet);
            }
            now += PASTE_KEY_HOLD.min(PASTE_KEY_GAP);
        }

        let mut presses = Vec::new();
        let mut releases = 0usize;
        for packet in &packets {
            let usage = packet[7];
            if usage != 0 {
                presses.push((packet[5], usage));
            } else {
                assert_eq!(&packet[5..13], &[0u8; 8], "release report must clear state");
                releases += 1;
            }
        }

        let progress = plan.job.progress();
        assert_eq!(progress.typed_chars, plan.total_chars);
        assert_eq!(progress.steps_sent, total_steps);
        self.trace.lock().unwrap().runs.push(TypedRun {
            layout: self.current.id.clone(),
            presses,
            releases,
            packets: packets.len(),
        });

        Ok(json!({
            "layout": self.current.id,
            "typed_chars": progress.typed_chars,
            "skipped_chars": progress.skipped_chars,
            "unsupported": plan.unsupported.iter().collect::<String>(),
            "total_steps": total_steps,
            "packets": packets.len(),
        }))
    }

    fn keyboard_press_key(&mut self, _request: KeyPressRequest) -> Result<Value, ToolError> {
        Self::unsupported("keyboard_press_key")
    }

    fn keyboard_send_keys(
        &mut self,
        _keys: Vec<String>,
        _hold_ms: u64,
    ) -> Result<Value, ToolError> {
        Self::unsupported("keyboard_send_keys")
    }

    fn keyboard_function_key(&mut self, _key: String, _hold_ms: u64) -> Result<Value, ToolError> {
        Self::unsupported("keyboard_function_key")
    }

    fn keyboard_ctrl_alt_del(&mut self) -> Result<Value, ToolError> {
        Self::unsupported("keyboard_ctrl_alt_del")
    }

    fn keyboard_key_down(&mut self, _key: String) -> Result<Value, ToolError> {
        Self::unsupported("keyboard_key_down")
    }

    fn keyboard_key_up(&mut self, _key: String) -> Result<Value, ToolError> {
        Self::unsupported("keyboard_key_up")
    }

    fn keyboard_release_all(&mut self) -> Result<Value, ToolError> {
        Ok(json!({"released": true}))
    }

    fn keyboard_set_layout(&mut self, layout: String) -> Result<Value, ToolError> {
        let Some(next) = self.catalog.get(&layout).cloned() else {
            return Err(ToolError::new(
                "unknown_layout",
                format!(
                    "unknown keyboard layout '{layout}'; available: {}",
                    self.catalog.ids().collect::<Vec<_>>().join(", ")
                ),
            ));
        };
        self.current = next;
        self.trace.lock().unwrap().layout = self.current.id.clone();
        Ok(json!({
            "layout": self.current.id,
            "name": self.current.name,
        }))
    }

    fn usb_switch(&mut self, _target: UsbTarget) -> Result<Value, ToolError> {
        Self::unsupported("usb_switch")
    }
}

fn initialize(server: &mut McpServer) {
    let response = server
        .handle_value(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "layout-completeness", "version": "1.0"}
            }
        }))
        .expect("initialize response");
    assert_eq!(response["result"]["protocolVersion"], json!("2025-06-18"));
}

fn call_tool(server: &mut McpServer, id: u64, name: &str, arguments: Value) -> Value {
    let response = server
        .handle_value(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        }))
        .unwrap_or_else(|| panic!("{name}: missing response"));
    assert!(
        response.get("error").is_none(),
        "{name}: unexpected protocol error: {response}"
    );
    response["result"].clone()
}

fn payload(result: &Value) -> Value {
    let text = result["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("missing text content: {result}"));
    serde_json::from_str(text).unwrap_or_else(|error| panic!("bad payload {text}: {error}"))
}

fn expected_presses(layout: &KeyboardLayout, text: &str) -> Vec<(u8, u8)> {
    let mut presses = Vec::new();
    for ch in text.chars() {
        let steps = layout
            .steps_for_char(ch)
            .unwrap_or_else(|| panic!("{}: cannot resolve {ch:?}", layout.id));
        for step in steps.iter() {
            presses.push((step.modifiers, step.usage));
        }
    }
    presses
}

/// All printable ASCII plus every character this layout maps (char_mapping and
/// unicode_map), minus control characters. Sorted for deterministic output.
fn completeness_text(layout: &KeyboardLayout) -> String {
    let mut chars: BTreeSet<char> = (0x20u8..=0x7E).map(char::from).collect();
    chars.extend(layout.char_mapping.keys().copied());
    chars.extend(layout.unicode_map.keys().copied());
    chars.retain(|ch| !ch.is_control());
    chars.into_iter().collect()
}

#[test]
fn all_builtin_layouts_type_full_character_set_via_mcp() {
    let catalog = LayoutCatalog::builtin();
    let layout_ids: Vec<String> = catalog.ids().map(str::to_string).collect();
    assert_eq!(layout_ids.len(), 14, "expected 14 built-in layouts");

    let (controller, trace) = LayoutController::new();
    let mut server = McpServer::new(Box::new(controller));
    initialize(&mut server);

    let mut total_chars = 0usize;
    let mut total_steps = 0usize;
    let mut total_packets = 0usize;
    let mut request_id = 10u64;

    for id in &layout_ids {
        let layout = catalog.get(id).expect("built-in layout");

        let select = call_tool(
            &mut server,
            request_id,
            "keyboard_set_layout",
            json!({"layout": id}),
        );
        request_id += 1;
        assert_eq!(select["isError"], json!(false), "{id}: {select}");
        let select_payload = payload(&select);
        assert_eq!(select_payload["ok"], json!(true));
        assert_eq!(select_payload["layout"], json!(id));
        assert_eq!(trace.lock().unwrap().layout, *id);

        let text = completeness_text(layout);
        let char_count = text.chars().count();
        let expected = expected_presses(layout, &text);
        assert!(
            char_count <= 4000,
            "{id}: completeness text has {char_count} chars (MCP limit 4000)"
        );

        let typed = call_tool(
            &mut server,
            request_id,
            "keyboard_type_text",
            json!({"text": text}),
        );
        request_id += 1;
        assert_eq!(typed["isError"], json!(false), "{id}: {typed}");
        let typed_payload = payload(&typed);
        assert_eq!(typed_payload["ok"], json!(true), "{id}: {typed_payload}");
        assert_eq!(
            typed_payload["layout"],
            json!(id),
            "{id}: wrong active layout in result"
        );
        assert_eq!(
            typed_payload["typed_chars"],
            json!(char_count),
            "{id}: every character must be typed"
        );
        assert_eq!(
            typed_payload["skipped_chars"],
            json!(0),
            "{id}: keyboard layout completeness failure: {typed_payload}"
        );
        assert_eq!(
            typed_payload["unsupported"],
            json!(""),
            "{id}: unsupported characters: {typed_payload}"
        );
        assert_eq!(
            typed_payload["total_steps"],
            json!(expected.len()),
            "{id}: step count mismatch"
        );
        assert_eq!(
            typed_payload["packets"],
            json!(expected.len() * 2),
            "{id}: each key step needs press + release reports"
        );

        let trace = trace.lock().unwrap();
        let run = trace.runs.last().expect("typed run recorded");
        assert_eq!(run.layout, *id);
        assert_eq!(run.presses, expected, "{id}: HID report sequence mismatch");
        assert_eq!(run.releases, expected.len(), "{id}: release report count");
        assert_eq!(run.packets, expected.len() * 2, "{id}: packet count");

        total_chars += char_count;
        total_steps += expected.len();
        total_packets += expected.len() * 2;
    }

    let status = call_tool(&mut server, request_id, "system_status", json!({}));
    let status_payload = payload(&status);
    assert_eq!(
        status_payload["keyboard_layout_id"],
        json!(layout_ids.last().unwrap())
    );

    // Keeps the test self-documenting when run with --nocapture.
    println!(
        "keyboard layout completeness via MCP: {} layouts, {total_chars} chars, {total_steps} steps, {total_packets} packets",
        layout_ids.len()
    );
}

#[test]
fn unknown_layout_is_rejected_and_active_layout_is_kept() {
    let (controller, trace) = LayoutController::new();
    let mut server = McpServer::new(Box::new(controller));
    initialize(&mut server);

    let select = call_tool(
        &mut server,
        2,
        "keyboard_set_layout",
        json!({"layout": "qwertz_de"}),
    );
    assert_eq!(select["isError"], json!(false));
    assert_eq!(trace.lock().unwrap().layout, "qwertz_de");

    let missing = call_tool(
        &mut server,
        3,
        "keyboard_set_layout",
        json!({"layout": "no_such_layout"}),
    );
    assert_eq!(missing["isError"], json!(true), "{missing}");
    let missing_payload = payload(&missing);
    assert_eq!(missing_payload["ok"], json!(false));
    assert_eq!(missing_payload["error"]["code"], json!("unknown_layout"));
    assert!(missing_payload["error"]["message"]
        .as_str()
        .unwrap()
        .contains("no_such_layout"));
    assert_eq!(
        trace.lock().unwrap().layout,
        "qwertz_de",
        "failed layout switch must keep the previous layout"
    );
}
