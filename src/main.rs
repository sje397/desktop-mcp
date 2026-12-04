use base64::Engine;
use image::{imageops::FilterType, DynamicImage, ImageFormat};
use rdev::{simulate, Button, EventType, Key};
use screenshots::Screen;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::thread;
use std::time::Duration;

// ============================================================================
// Screen Recording permission
// ============================================================================
//
// Asking is not optional, and not because of politeness. A process without the
// Screen Recording grant can still call the capture API, and it SUCCEEDS: it
// gets back a real image of the desktop wallpaper, with no error, no warning
// and nothing in the pixels or the metadata that says so. Measured 2026-12-01.
// So the failure mode of a missing grant is not "capture failed", it is
// "captured a picture of the wrong thing and reported success", which a caller
// cannot tell from a working capture of an empty desktop.
//
// `screenshots` (0.8) never calls these, so without them the app is never
// enrolled in the Screen Recording list and the user has nothing to switch on.
// Preflight answers without side effects; Request raises the system dialog and
// puts the app in the list, switched off.
//
// Granting does not take effect in a running process: macOS samples the
// authorisation when the process first asks. After a grant the server has to be
// restarted, which is why the error below says so rather than inviting a retry
// that would fail the same way.
#[cfg(target_os = "macos")]
mod screen_recording {
    extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
        fn CGRequestScreenCaptureAccess() -> bool;
    }

    /// True if this process already holds the grant. No side effects.
    pub fn granted() -> bool {
        unsafe { CGPreflightScreenCaptureAccess() }
    }

    /// Ask macOS to enrol this app and show the dialog. Returns the same answer
    /// as `granted()`: false on the first call, always, because the user has
    /// not clicked yet.
    pub fn request() -> bool {
        unsafe { CGRequestScreenCaptureAccess() }
    }
}

#[cfg(not(target_os = "macos"))]
mod screen_recording {
    pub fn granted() -> bool {
        true
    }
    pub fn request() -> bool {
        true
    }
}

/// Refuse to hand back a wallpaper-with-a-success-status.
fn ensure_screen_recording() -> Result<(), String> {
    if screen_recording::granted() {
        return Ok(());
    }

    // Raises the system dialog and enrols the app in the settings list.
    let _ = screen_recording::request();

    Err(
        "Screen Recording permission is not granted, so the capture was abandoned \
         rather than returning a screenshot of the wallpaper. macOS has just been \
         asked to show the permission dialog; if it did not appear, add this app \
         under System Settings > Privacy & Security > Screen Recording. \
         The grant is only sampled when the process starts, so the server has to \
         be restarted before it takes effect — if it runs as a LaunchAgent, \
         `launchctl kickstart -k gui/$(id -u)/<your-agent-label>`."
            .to_string(),
    )
}

// ============================================================================
// MCP Protocol Types
// ============================================================================
// ============================================================================
// MCP Protocol Types
// ============================================================================

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: String,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: String,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
}

// ============================================================================
// Tool Definitions
// ============================================================================

fn get_tools() -> Value {
    json!([
        {
            "name": "screen_capture",
            "description": "Capture a screenshot of a specific screen or region. Returns base64-encoded JPEG with automatic downscaling for efficiency. Use get_screen_info to list available screens.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "screen_index": {
                        "type": "integer",
                        "description": "Index of the screen to capture (default: 0, the primary screen). Use get_screen_info to see available screens.",
                        "default": 0
                    },
                    "region": {
                        "type": "object",
                        "description": "Optional region to capture in logical pixels (same coordinate system as get_screen_info). If not provided, captures entire screen.",
                        "properties": {
                            "x": { "type": "integer", "description": "X coordinate of top-left corner" },
                            "y": { "type": "integer", "description": "Y coordinate of top-left corner" },
                            "width": { "type": "integer", "description": "Width of region" },
                            "height": { "type": "integer", "description": "Height of region" }
                        },
                        "required": ["x", "y", "width", "height"]
                    },
                    "max_width": {
                        "type": "integer",
                        "description": "Maximum width for downscaling (default: 1280)",
                        "default": 1280
                    },
                    "max_height": {
                        "type": "integer",
                        "description": "Maximum height for downscaling (default: 720)",
                        "default": 720
                    },
                    "quality": {
                        "type": "integer",
                        "description": "JPEG quality 1-100 (default: 80)",
                        "default": 80,
                        "minimum": 1,
                        "maximum": 100
                    }
                }
            }
        },
        {
            "name": "mouse_move",
            "description": "Move the mouse cursor to a specific position",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x": { "type": "number", "description": "X coordinate" },
                    "y": { "type": "number", "description": "Y coordinate" }
                },
                "required": ["x", "y"]
            }
        },
        {
            "name": "mouse_click",
            "description": "Click the mouse at the current position or a specific location",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x": { "type": "number", "description": "X coordinate (optional, uses current position if not provided)" },
                    "y": { "type": "number", "description": "Y coordinate (optional, uses current position if not provided)" },
                    "button": {
                        "type": "string",
                        "enum": ["left", "right", "middle"],
                        "description": "Mouse button to click (default: left)",
                        "default": "left"
                    },
                    "double_click": {
                        "type": "boolean",
                        "description": "Whether to double-click (default: false)",
                        "default": false
                    }
                }
            }
        },
        {
            "name": "mouse_drag",
            "description": "Drag the mouse from one position to another",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "from_x": { "type": "number", "description": "Starting X coordinate" },
                    "from_y": { "type": "number", "description": "Starting Y coordinate" },
                    "to_x": { "type": "number", "description": "Ending X coordinate" },
                    "to_y": { "type": "number", "description": "Ending Y coordinate" },
                    "button": {
                        "type": "string",
                        "enum": ["left", "right", "middle"],
                        "description": "Mouse button to hold during drag (default: left)",
                        "default": "left"
                    },
                    "duration_ms": {
                        "type": "integer",
                        "description": "Duration of drag in milliseconds (default: 500)",
                        "default": 500
                    }
                },
                "required": ["from_x", "from_y", "to_x", "to_y"]
            }
        },
        {
            "name": "key_tap",
            "description": "Press and release a single key, optionally with modifiers",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": {
                        "type": "string",
                        "description": "Key to press (e.g., 'a', 'Enter', 'Tab', 'F1', 'Escape')"
                    },
                    "modifiers": {
                        "type": "array",
                        "items": {
                            "type": "string",
                            "enum": ["shift", "control", "alt", "meta"]
                        },
                        "description": "Modifier keys to hold during the key press"
                    }
                },
                "required": ["key"]
            }
        },
        {
            "name": "type_text",
            "description": "Type a string of text character by character",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": {
                        "type": "string",
                        "description": "Text to type"
                    },
                    "delay_ms": {
                        "type": "integer",
                        "description": "Delay between keystrokes in milliseconds (default: 20)",
                        "default": 20
                    }
                },
                "required": ["text"]
            }
        },
        {
            "name": "get_screen_info",
            "description": "Get information about available screens",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "get_mouse_position",
            "description": "Get the current mouse cursor position",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "mouse_scroll",
            "description": "Scroll the mouse wheel. Positive delta_y scrolls up, negative scrolls down. Positive delta_x scrolls right, negative scrolls left.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "delta_x": {
                        "type": "integer",
                        "description": "Horizontal scroll amount (positive = right, negative = left)",
                        "default": 0
                    },
                    "delta_y": {
                        "type": "integer",
                        "description": "Vertical scroll amount (positive = up, negative = down)",
                        "default": 0
                    }
                }
            }
        }
    ])
}

// ============================================================================
// Screenshot Implementation
// ============================================================================

/// Downscale to fit within (max_width, max_height) preserving aspect ratio.
/// Returns the input unchanged when it already fits.
pub fn fit_size(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    if width <= max_width && height <= max_height {
        return (width, height);
    }
    let scale = (max_width as f64 / width as f64).min(max_height as f64 / height as f64);
    let tw = ((width as f64) * scale).round().max(1.0) as u32;
    let th = ((height as f64) * scale).round().max(1.0) as u32;
    (tw, th)
}

fn capture_screenshot(
    screen_index: Option<usize>,
    region: Option<(i32, i32, u32, u32)>,
    max_width: u32,
    max_height: u32,
    _quality: u8, // TODO: implement quality control for JPEG encoder
) -> Result<String, String> {
    ensure_screen_recording()?;

    // Capture screenshot
    let screens = Screen::all().map_err(|e| format!("Failed to get screens: {:?}", e))?;
    let idx = screen_index.unwrap_or(0);
    let screen = screens.get(idx).ok_or_else(|| {
        format!("Screen index {} not found. Available screens: 0-{}", idx, screens.len().saturating_sub(1))
    })?;
    
    // Get scale factor for coordinate conversion (logical -> physical pixels)
    // This ensures region coordinates match what get_screen_info reports
    let scale_factor = screen.display_info.scale_factor as f64;
    
    let capture = screen
        .capture()
        .map_err(|e| format!("Failed to capture: {:?}", e))?;

    // Convert to DynamicImage
    let img = DynamicImage::ImageRgba8(
        image::RgbaImage::from_raw(capture.width(), capture.height(), capture.into_vec())
            .ok_or("Failed to create image from buffer")?,
    );

    // Crop if region specified
    // Convert logical coordinates (as reported by get_screen_info) to physical pixels
    let img = if let Some((x, y, w, h)) = region {
        let physical_x = (x as f64 * scale_factor) as u32;
        let physical_y = (y as f64 * scale_factor) as u32;
        let physical_w = (w as f64 * scale_factor) as u32;
        let physical_h = (h as f64 * scale_factor) as u32;
        img.crop_imm(physical_x, physical_y, physical_w, physical_h)
    } else {
        img
    };

    // Resize if needed
    let resized = if img.width() > max_width || img.height() > max_height {
        // Aspect-preserving: resize() to the exact max dimensions would
        // stretch, and pixel coordinates taken from a stretched capture
        // would not map back to the screen.
        let (tw, th) = fit_size(img.width(), img.height(), max_width, max_height);
        img.resize(tw, th, FilterType::Lanczos3)
    } else {
        img
    };

    // Convert to JPEG
    let mut jpeg_bytes = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut jpeg_bytes);

    resized
        .write_to(&mut cursor, ImageFormat::Jpeg)
        .map_err(|e| format!("Failed to encode JPEG: {:?}", e))?;

    // Encode to base64
    let base64_str = base64::engine::general_purpose::STANDARD.encode(&jpeg_bytes);

    Ok(base64_str)
}

fn get_screen_info() -> Result<Value, String> {
    let screens = Screen::all().map_err(|e| format!("Failed to get screens: {:?}", e))?;

    let screen_info: Vec<Value> = screens
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let info = &s.display_info;
            json!({
                "index": i,
                "id": info.id,
                "x": info.x,
                "y": info.y,
                "width": info.width,
                "height": info.height,
                "scale_factor": info.scale_factor,
                "is_primary": info.is_primary,
            })
        })
        .collect();

    Ok(json!({ 
        "screens": screen_info,
        "count": screens.len()
    }))
}

#[cfg(target_os = "macos")]
fn get_mouse_position() -> Result<Value, String> {
    use core_graphics::event::CGEvent;
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|_| "Failed to create event source")?;
    
    let event = CGEvent::new(source)
        .map_err(|_| "Failed to create event")?;
    
    let point = event.location();
    
    Ok(json!({
        "x": point.x,
        "y": point.y
    }))
}

#[cfg(not(target_os = "macos"))]
fn get_mouse_position() -> Result<Value, String> {
    Err("get_mouse_position is only supported on macOS".to_string())
}

// ============================================================================
// Input Simulation Implementation
// ============================================================================

fn do_mouse_move(x: f64, y: f64) -> Result<(), String> {
    simulate(&EventType::MouseMove { x, y }).map_err(|e| format!("Mouse move failed: {:?}", e))
}

fn do_mouse_click(
    x: Option<f64>,
    y: Option<f64>,
    button: &str,
    double_click: bool,
) -> Result<(), String> {
    // Move if coordinates provided
    if let (Some(x), Some(y)) = (x, y) {
        do_mouse_move(x, y)?;
        thread::sleep(Duration::from_millis(10));
    }

    let btn = match button {
        "right" => Button::Right,
        "middle" => Button::Middle,
        _ => Button::Left,
    };

    // Click
    simulate(&EventType::ButtonPress(btn)).map_err(|e| format!("Button press failed: {:?}", e))?;
    thread::sleep(Duration::from_millis(10));
    simulate(&EventType::ButtonRelease(btn))
        .map_err(|e| format!("Button release failed: {:?}", e))?;

    // Double click if requested
    if double_click {
        thread::sleep(Duration::from_millis(50));
        simulate(&EventType::ButtonPress(btn))
            .map_err(|e| format!("Button press failed: {:?}", e))?;
        thread::sleep(Duration::from_millis(10));
        simulate(&EventType::ButtonRelease(btn))
            .map_err(|e| format!("Button release failed: {:?}", e))?;
    }

    Ok(())
}

#[cfg(target_os = "macos")]
fn do_drag_move(x: f64, y: f64, button: Button) -> Result<(), String> {
    use core_graphics::event::{CGEvent, CGEventType, CGMouseButton};
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
    use core_graphics::geometry::CGPoint;

    let event_type = match button {
        Button::Left => CGEventType::LeftMouseDragged,
        Button::Right => CGEventType::RightMouseDragged,
        _ => CGEventType::OtherMouseDragged,
    };

    let cg_button = match button {
        Button::Left => CGMouseButton::Left,
        Button::Right => CGMouseButton::Right,
        _ => CGMouseButton::Center,
    };

    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|_| "Failed to create event source")?;

    let point = CGPoint::new(x, y);
    let event = CGEvent::new_mouse_event(source, event_type, point, cg_button)
        .map_err(|_| "Failed to create drag event")?;

    event.post(core_graphics::event::CGEventTapLocation::HID);
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn do_drag_move(x: f64, y: f64, _button: Button) -> Result<(), String> {
    simulate(&EventType::MouseMove { x, y }).map_err(|e| format!("Mouse move failed: {:?}", e))
}

fn do_mouse_drag(
    from_x: f64,
    from_y: f64,
    to_x: f64,
    to_y: f64,
    button: &str,
    duration_ms: u64,
) -> Result<(), String> {
    let btn = match button {
        "right" => Button::Right,
        "middle" => Button::Middle,
        _ => Button::Left,
    };

    // Move to start position
    do_mouse_move(from_x, from_y)?;
    thread::sleep(Duration::from_millis(20));

    // Press button
    simulate(&EventType::ButtonPress(btn)).map_err(|e| format!("Button press failed: {:?}", e))?;
    thread::sleep(Duration::from_millis(20));

    // Interpolate drag movement
    let steps = 20;
    let step_delay = duration_ms / steps;
    for i in 1..=steps {
        let t = i as f64 / steps as f64;
        let x = from_x + (to_x - from_x) * t;
        let y = from_y + (to_y - from_y) * t;
        do_drag_move(x, y, btn)?;
        thread::sleep(Duration::from_millis(step_delay));
    }

    // Release button
    simulate(&EventType::ButtonRelease(btn))
        .map_err(|e| format!("Button release failed: {:?}", e))?;

    Ok(())
}

fn parse_key(key_str: &str) -> Option<Key> {
    match key_str.to_lowercase().as_str() {
        "a" => Some(Key::KeyA),
        "b" => Some(Key::KeyB),
        "c" => Some(Key::KeyC),
        "d" => Some(Key::KeyD),
        "e" => Some(Key::KeyE),
        "f" => Some(Key::KeyF),
        "g" => Some(Key::KeyG),
        "h" => Some(Key::KeyH),
        "i" => Some(Key::KeyI),
        "j" => Some(Key::KeyJ),
        "k" => Some(Key::KeyK),
        "l" => Some(Key::KeyL),
        "m" => Some(Key::KeyM),
        "n" => Some(Key::KeyN),
        "o" => Some(Key::KeyO),
        "p" => Some(Key::KeyP),
        "q" => Some(Key::KeyQ),
        "r" => Some(Key::KeyR),
        "s" => Some(Key::KeyS),
        "t" => Some(Key::KeyT),
        "u" => Some(Key::KeyU),
        "v" => Some(Key::KeyV),
        "w" => Some(Key::KeyW),
        "x" => Some(Key::KeyX),
        "y" => Some(Key::KeyY),
        "z" => Some(Key::KeyZ),
        "0" => Some(Key::Num0),
        "1" => Some(Key::Num1),
        "2" => Some(Key::Num2),
        "3" => Some(Key::Num3),
        "4" => Some(Key::Num4),
        "5" => Some(Key::Num5),
        "6" => Some(Key::Num6),
        "7" => Some(Key::Num7),
        "8" => Some(Key::Num8),
        "9" => Some(Key::Num9),
        "enter" | "return" => Some(Key::Return),
        "tab" => Some(Key::Tab),
        "space" | " " => Some(Key::Space),
        "backspace" => Some(Key::Backspace),
        "delete" => Some(Key::Delete),
        "escape" | "esc" => Some(Key::Escape),
        "up" | "uparrow" => Some(Key::UpArrow),
        "down" | "downarrow" => Some(Key::DownArrow),
        "left" | "leftarrow" => Some(Key::LeftArrow),
        "right" | "rightarrow" => Some(Key::RightArrow),
        "home" => Some(Key::Home),
        "end" => Some(Key::End),
        "pageup" => Some(Key::PageUp),
        "pagedown" => Some(Key::PageDown),
        "f1" => Some(Key::F1),
        "f2" => Some(Key::F2),
        "f3" => Some(Key::F3),
        "f4" => Some(Key::F4),
        "f5" => Some(Key::F5),
        "f6" => Some(Key::F6),
        "f7" => Some(Key::F7),
        "f8" => Some(Key::F8),
        "f9" => Some(Key::F9),
        "f10" => Some(Key::F10),
        "f11" => Some(Key::F11),
        "f12" => Some(Key::F12),
        "capslock" => Some(Key::CapsLock),
        "shift" => Some(Key::ShiftLeft),
        "control" | "ctrl" => Some(Key::ControlLeft),
        "alt" | "option" => Some(Key::Alt),
        "meta" | "command" | "cmd" | "super" | "win" => Some(Key::MetaLeft),
        "-" | "minus" => Some(Key::Minus),
        "=" | "equal" => Some(Key::Equal),
        "[" | "leftbracket" => Some(Key::LeftBracket),
        "]" | "rightbracket" => Some(Key::RightBracket),
        "\\" | "backslash" => Some(Key::BackSlash),
        ";" | "semicolon" => Some(Key::SemiColon),
        "'" | "quote" => Some(Key::Quote),
        "," | "comma" => Some(Key::Comma),
        "." | "dot" | "period" => Some(Key::Dot),
        "/" | "slash" => Some(Key::Slash),
        "`" | "backquote" | "grave" => Some(Key::BackQuote),
        _ => None,
    }
}

fn get_modifier_key(modifier: &str) -> Option<Key> {
    match modifier.to_lowercase().as_str() {
        "shift" => Some(Key::ShiftLeft),
        "control" | "ctrl" => Some(Key::ControlLeft),
        "alt" | "option" => Some(Key::Alt),
        "meta" | "command" | "cmd" | "super" | "win" => Some(Key::MetaLeft),
        _ => None,
    }
}

#[cfg(target_os = "macos")]
fn do_key_tap(key_str: &str, modifiers: &[String]) -> Result<(), String> {
    let key = parse_key(key_str).ok_or_else(|| format!("Unknown key: {}", key_str))?;
    let mod_keys: Vec<Key> = modifiers.iter().filter_map(|m| get_modifier_key(m)).collect();
    post_kb_events(&build_tap_stream(key, &mod_keys))
}

#[cfg(not(target_os = "macos"))]
fn do_key_tap(key_str: &str, modifiers: &[String]) -> Result<(), String> {
    let key = parse_key(key_str).ok_or_else(|| format!("Unknown key: {}", key_str))?;

    // Press modifiers
    for modifier in modifiers {
        if let Some(mod_key) = get_modifier_key(modifier) {
            simulate(&EventType::KeyPress(mod_key))
                .map_err(|e| format!("Modifier press failed: {:?}", e))?;
        }
    }

    thread::sleep(Duration::from_millis(10));

    // Press and release key
    simulate(&EventType::KeyPress(key)).map_err(|e| format!("Key press failed: {:?}", e))?;
    thread::sleep(Duration::from_millis(10));
    simulate(&EventType::KeyRelease(key)).map_err(|e| format!("Key release failed: {:?}", e))?;

    thread::sleep(Duration::from_millis(10));

    // Release modifiers (in reverse order)
    for modifier in modifiers.iter().rev() {
        if let Some(mod_key) = get_modifier_key(modifier) {
            simulate(&EventType::KeyRelease(mod_key))
                .map_err(|e| format!("Modifier release failed: {:?}", e))?;
        }
    }

    Ok(())
}

#[cfg(target_os = "macos")]
fn do_type_text(text: &str, delay_ms: u64) -> Result<(), String> {
    for c in text.chars() {
        let (key, needs_shift) = char_to_key(c);

        if let Some(k) = key {
            if let Some(code) = mac_code(k) {
                post_kb_events(&build_type_char_stream(code, needs_shift))?;
            }
            thread::sleep(Duration::from_millis(delay_ms));
        }
    }

    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn do_type_text(text: &str, delay_ms: u64) -> Result<(), String> {
    for c in text.chars() {
        let (key, needs_shift) = char_to_key(c);

        if let Some(k) = key {
            if needs_shift {
                simulate(&EventType::KeyPress(Key::ShiftLeft))
                    .map_err(|e| format!("Shift press failed: {:?}", e))?;
                thread::sleep(Duration::from_millis(5));
            }

            simulate(&EventType::KeyPress(k)).map_err(|e| format!("Key press failed: {:?}", e))?;
            thread::sleep(Duration::from_millis(5));
            simulate(&EventType::KeyRelease(k))
                .map_err(|e| format!("Key release failed: {:?}", e))?;

            if needs_shift {
                thread::sleep(Duration::from_millis(5));
                simulate(&EventType::KeyRelease(Key::ShiftLeft))
                    .map_err(|e| format!("Shift release failed: {:?}", e))?;
            }

            thread::sleep(Duration::from_millis(delay_ms));
        }
    }

    Ok(())
}

fn char_to_key(c: char) -> (Option<Key>, bool) {
    match c {
        'a'..='z' => (parse_key(&c.to_string()), false),
        'A'..='Z' => (parse_key(&c.to_lowercase().to_string()), true),
        '0'..='9' => (parse_key(&c.to_string()), false),
        ' ' => (Some(Key::Space), false),
        '\n' => (Some(Key::Return), false),
        '\t' => (Some(Key::Tab), false),
        '-' => (Some(Key::Minus), false),
        '=' => (Some(Key::Equal), false),
        '[' => (Some(Key::LeftBracket), false),
        ']' => (Some(Key::RightBracket), false),
        '\\' => (Some(Key::BackSlash), false),
        ';' => (Some(Key::SemiColon), false),
        '\'' => (Some(Key::Quote), false),
        ',' => (Some(Key::Comma), false),
        '.' => (Some(Key::Dot), false),
        '/' => (Some(Key::Slash), false),
        '`' => (Some(Key::BackQuote), false),
        // Shifted characters
        '!' => (Some(Key::Num1), true),
        '@' => (Some(Key::Num2), true),
        '#' => (Some(Key::Num3), true),
        '$' => (Some(Key::Num4), true),
        '%' => (Some(Key::Num5), true),
        '^' => (Some(Key::Num6), true),
        '&' => (Some(Key::Num7), true),
        '*' => (Some(Key::Num8), true),
        '(' => (Some(Key::Num9), true),
        ')' => (Some(Key::Num0), true),
        '_' => (Some(Key::Minus), true),
        '+' => (Some(Key::Equal), true),
        '{' => (Some(Key::LeftBracket), true),
        '}' => (Some(Key::RightBracket), true),
        '|' => (Some(Key::BackSlash), true),
        ':' => (Some(Key::SemiColon), true),
        '"' => (Some(Key::Quote), true),
        '<' => (Some(Key::Comma), true),
        '>' => (Some(Key::Dot), true),
        '?' => (Some(Key::Slash), true),
        '~' => (Some(Key::BackQuote), true),
        _ => (None, false),
    }
}

// ============================================================================
// Keyboard event streams
// ============================================================================
//
// Measured 2026-12-05 with a CGEvent matrix (NSEvent.modifierFlags read back
// after each stream): rdev posts keyboard CGEvents with no flags at all, and
// ANY F-row event latches the system fn bit regardless of the flags on the
// event; the bit persists into every later keystroke until an explicit fn
// tap clears it (fn+delete becomes forward-delete, fn+arrows become
// home/end). A plain modifier+letter stream did NOT leave cmd stuck on this
// machine, so the streams below carry, on every event, the modifier state
// that event produces — the invariant that makes the stream self-consistent
// for clients that read the flags field — and F-key streams end with the
// fn-clearing tap. The builders are pure so the invariant is testable.

pub const MOD_SHIFT: u64 = 0x00020000;
pub const MOD_CONTROL: u64 = 0x00040000;
pub const MOD_OPTION: u64 = 0x00080000;
pub const MOD_COMMAND: u64 = 0x00100000;
pub const MOD_FUNCTION: u64 = 0x00800000;

/// Apple HID keyboard event: virtual key code, down/up, modifier state the
/// event produces.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct KbEvent {
    pub code: u16,
    pub down: bool,
    pub flags: u64,
}

const FN_CODE: u16 = 63; // 0x3F, the fn key itself

/// Apple virtual key codes. Values copied from rdev 0.5.3's macos keycodes
/// table; the four navigation keys and forward-delete are absent from rdev
/// (key_tap on them failed with SimulateError), so they are standard codes.
fn mac_code(key: Key) -> Option<u16> {
    let code = match key {
        Key::KeyA => 0,
        Key::KeyB => 11,
        Key::KeyC => 8,
        Key::KeyD => 2,
        Key::KeyE => 14,
        Key::KeyF => 3,
        Key::KeyG => 5,
        Key::KeyH => 4,
        Key::KeyI => 34,
        Key::KeyJ => 38,
        Key::KeyK => 40,
        Key::KeyL => 37,
        Key::KeyM => 46,
        Key::KeyN => 45,
        Key::KeyO => 31,
        Key::KeyP => 35,
        Key::KeyQ => 12,
        Key::KeyR => 15,
        Key::KeyS => 1,
        Key::KeyT => 17,
        Key::KeyU => 32,
        Key::KeyV => 9,
        Key::KeyW => 13,
        Key::KeyX => 7,
        Key::KeyY => 16,
        Key::KeyZ => 6,
        Key::Num0 => 29,
        Key::Num1 => 18,
        Key::Num2 => 19,
        Key::Num3 => 20,
        Key::Num4 => 21,
        Key::Num5 => 23,
        Key::Num6 => 22,
        Key::Num7 => 26,
        Key::Num8 => 28,
        Key::Num9 => 25,
        Key::Return => 36,
        Key::Tab => 48,
        Key::Space => 49,
        Key::Backspace => 51,
        Key::Delete => 117,
        Key::Escape => 53,
        Key::UpArrow => 126,
        Key::DownArrow => 125,
        Key::LeftArrow => 123,
        Key::RightArrow => 124,
        Key::Home => 115,
        Key::End => 119,
        Key::PageUp => 116,
        Key::PageDown => 121,
        Key::F1 => 122,
        Key::F2 => 120,
        Key::F3 => 99,
        Key::F4 => 118,
        Key::F5 => 96,
        Key::F6 => 97,
        Key::F7 => 98,
        Key::F8 => 100,
        Key::F9 => 101,
        Key::F10 => 109,
        Key::F11 => 103,
        Key::F12 => 111,
        Key::CapsLock => 57,
        Key::ShiftLeft => 56,
        Key::ControlLeft => 59,
        Key::Alt => 58,
        Key::MetaLeft => 55,
        Key::Minus => 27,
        Key::Equal => 24,
        Key::LeftBracket => 33,
        Key::RightBracket => 30,
        Key::BackSlash => 42,
        Key::SemiColon => 41,
        Key::Quote => 39,
        Key::Comma => 43,
        Key::Dot => 47,
        Key::Slash => 44,
        Key::BackQuote => 50,
        _ => return None,
    };
    Some(code)
}

fn modifier_bit(key: Key) -> Option<u64> {
    match key {
        Key::ShiftLeft => Some(MOD_SHIFT),
        Key::ControlLeft => Some(MOD_CONTROL),
        Key::Alt => Some(MOD_OPTION),
        Key::MetaLeft => Some(MOD_COMMAND),
        _ => None,
    }
}

fn is_function_key(key: &Key) -> bool {
    matches!(
        key,
        Key::F1
            | Key::F2
            | Key::F3
            | Key::F4
            | Key::F5
            | Key::F6
            | Key::F7
            | Key::F8
            | Key::F9
            | Key::F10
            | Key::F11
            | Key::F12
    )
}

/// Full tap: modifiers down (each carrying the state it produces), the key
/// down and up under that state, modifiers up in reverse order, then — for an
/// F-row key — the fn-clearing tap that undoes the latch the F-row event
/// leaves behind.
pub fn build_tap_stream(key: Key, modifiers: &[Key]) -> Vec<KbEvent> {
    let mut stream = Vec::new();
    let mut state: u64 = 0;

    for mod_key in modifiers {
        if let Some(bit) = modifier_bit(*mod_key) {
            state |= bit;
            if let Some(code) = mac_code(*mod_key) {
                stream.push(KbEvent { code, down: true, flags: state });
            }
        }
    }

    if let Some(code) = mac_code(key) {
        stream.push(KbEvent { code, down: true, flags: state });
        stream.push(KbEvent { code, down: false, flags: state });
    }

    for mod_key in modifiers.iter().rev() {
        if let Some(bit) = modifier_bit(*mod_key) {
            state &= !bit;
            if let Some(code) = mac_code(*mod_key) {
                stream.push(KbEvent { code, down: false, flags: state });
            }
        }
    }

    if is_function_key(&key) {
        stream.push(KbEvent { code: FN_CODE, down: true, flags: 0 });
        stream.push(KbEvent { code: FN_CODE, down: false, flags: 0 });
    }

    stream
}

/// One typed character: shift down/up around it when the char needs shift,
/// with the shift state on the char events so flag-reading clients see the
/// same chord the keycode stream encodes.
pub fn build_type_char_stream(code: u16, shift: bool) -> Vec<KbEvent> {
    if shift {
        if let Some(shift_code) = mac_code(Key::ShiftLeft) {
            vec![
                KbEvent { code: shift_code, down: true, flags: MOD_SHIFT },
                KbEvent { code, down: true, flags: MOD_SHIFT },
                KbEvent { code, down: false, flags: MOD_SHIFT },
                KbEvent { code: shift_code, down: false, flags: 0 },
            ]
        } else {
            vec![KbEvent { code, down: true, flags: 0 }, KbEvent { code, down: false, flags: 0 }]
        }
    } else {
        vec![KbEvent { code, down: true, flags: 0 }, KbEvent { code, down: false, flags: 0 }]
    }
}

#[cfg(target_os = "macos")]
fn kb_flags(bits: u64) -> core_graphics::event::CGEventFlags {
    use core_graphics::event::CGEventFlags;
    let mut flags = CGEventFlags::empty();
    if bits & MOD_SHIFT != 0 {
        flags |= CGEventFlags::CGEventFlagShift;
    }
    if bits & MOD_CONTROL != 0 {
        flags |= CGEventFlags::CGEventFlagControl;
    }
    if bits & MOD_OPTION != 0 {
        flags |= CGEventFlags::CGEventFlagAlternate;
    }
    if bits & MOD_COMMAND != 0 {
        flags |= CGEventFlags::CGEventFlagCommand;
    }
    if bits & MOD_FUNCTION != 0 {
        flags |= CGEventFlags::CGEventFlagSecondaryFn;
    }
    flags
}

#[cfg(target_os = "macos")]
fn post_kb_events(stream: &[KbEvent]) -> Result<(), String> {
    use core_graphics::event::{CGEvent, CGEventTapLocation};
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
    for event in stream {
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|_| "CGEventSource::new failed")?;
        let cg_event = CGEvent::new_keyboard_event(source, event.code, event.down)
            .map_err(|_| format!("CGEvent::new_keyboard_event failed for code {}", event.code))?;
        cg_event.set_flags(kb_flags(event.flags));
        cg_event.post(CGEventTapLocation::HID);
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

// ============================================================================
// Tool Execution
// ============================================================================

fn execute_tool(name: &str, args: &Value) -> Result<Value, String> {
    match name {
        "screen_capture" => {
            let screen_index = args
                .get("screen_index")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize);
            let region = args.get("region").and_then(|r| {
                Some((
                    r.get("x")?.as_i64()? as i32,
                    r.get("y")?.as_i64()? as i32,
                    r.get("width")?.as_u64()? as u32,
                    r.get("height")?.as_u64()? as u32,
                ))
            });
            let max_width = args
                .get("max_width")
                .and_then(|v| v.as_u64())
                .unwrap_or(1280) as u32;
            let max_height = args
                .get("max_height")
                .and_then(|v| v.as_u64())
                .unwrap_or(720) as u32;
            let quality = args.get("quality").and_then(|v| v.as_u64()).unwrap_or(80) as u8;

            let base64_data = capture_screenshot(screen_index, region, max_width, max_height, quality)?;

            Ok(json!({
                "type": "image",
                "format": "jpeg",
                "encoding": "base64",
                "data": base64_data
            }))
        }

        "mouse_move" => {
            let x = args
                .get("x")
                .and_then(|v| v.as_f64())
                .ok_or("Missing x coordinate")?;
            let y = args
                .get("y")
                .and_then(|v| v.as_f64())
                .ok_or("Missing y coordinate")?;

            do_mouse_move(x, y)?;
            Ok(json!({ "success": true, "position": { "x": x, "y": y } }))
        }

        "mouse_click" => {
            let x = args.get("x").and_then(|v| v.as_f64());
            let y = args.get("y").and_then(|v| v.as_f64());
            let button = args
                .get("button")
                .and_then(|v| v.as_str())
                .unwrap_or("left");
            let double_click = args
                .get("double_click")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            do_mouse_click(x, y, button, double_click)?;
            Ok(json!({
                "success": true,
                "button": button,
                "double_click": double_click
            }))
        }

        "mouse_drag" => {
            let from_x = args
                .get("from_x")
                .and_then(|v| v.as_f64())
                .ok_or("Missing from_x")?;
            let from_y = args
                .get("from_y")
                .and_then(|v| v.as_f64())
                .ok_or("Missing from_y")?;
            let to_x = args
                .get("to_x")
                .and_then(|v| v.as_f64())
                .ok_or("Missing to_x")?;
            let to_y = args
                .get("to_y")
                .and_then(|v| v.as_f64())
                .ok_or("Missing to_y")?;
            let button = args
                .get("button")
                .and_then(|v| v.as_str())
                .unwrap_or("left");
            let duration_ms = args
                .get("duration_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(500);

            do_mouse_drag(from_x, from_y, to_x, to_y, button, duration_ms)?;
            Ok(json!({
                "success": true,
                "from": { "x": from_x, "y": from_y },
                "to": { "x": to_x, "y": to_y }
            }))
        }

        "key_tap" => {
            let key = args
                .get("key")
                .and_then(|v| v.as_str())
                .ok_or("Missing key")?;
            let modifiers: Vec<String> = args
                .get("modifiers")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();

            do_key_tap(key, &modifiers)?;
            Ok(json!({
                "success": true,
                "key": key,
                "modifiers": modifiers
            }))
        }

        "type_text" => {
            let text = args
                .get("text")
                .and_then(|v| v.as_str())
                .ok_or("Missing text")?;
            let delay_ms = args
                .get("delay_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(20);

            do_type_text(text, delay_ms)?;
            Ok(json!({
                "success": true,
                "length": text.len()
            }))
        }

        "get_screen_info" => get_screen_info(),

        "get_mouse_position" => get_mouse_position(),

        "mouse_scroll" => {
            let delta_x = args.get("delta_x").and_then(|v| v.as_i64()).unwrap_or(0);
            let delta_y = args.get("delta_y").and_then(|v| v.as_i64()).unwrap_or(0);

            simulate(&EventType::Wheel {
                delta_x,
                delta_y,
            })
            .map_err(|e| format!("Scroll failed: {:?}", e))?;

            Ok(json!({
                "success": true,
                "delta_x": delta_x,
                "delta_y": delta_y
            }))
        }

        _ => Err(format!("Unknown tool: {}", name)),
    }
}

// ============================================================================
// MCP Protocol Handler
// ============================================================================

fn handle_request(request: &JsonRpcRequest) -> JsonRpcResponse {
    let id = request.id.clone().unwrap_or(Value::Null);

    let result = match request.method.as_str() {
        "initialize" => Ok(json!({
            "protocolVersion": "2024-11-05",
            "serverInfo": {
                "name": "desktop-mcp",
                "version": env!("CARGO_PKG_VERSION")
            },
            "capabilities": {
                "tools": {}
            }
        })),

        "notifications/initialized" => {
            // This is a notification, no response needed
            return JsonRpcResponse {
                jsonrpc: "2.0".to_string(),
                id,
                result: Some(Value::Null),
                error: None,
            };
        }

        "tools/list" => Ok(json!({
            "tools": get_tools()
        })),

        "tools/call" => {
            let tool_name = request
                .params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let arguments = request
                .params
                .get("arguments")
                .cloned()
                .unwrap_or(json!({}));

            match execute_tool(tool_name, &arguments) {
                Ok(result) => Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&result).unwrap_or_default()
                    }]
                })),
                Err(e) => Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": format!("Error: {}", e)
                    }],
                    "isError": true
                })),
            }
        }

        _ => Err(JsonRpcError {
            code: -32601,
            message: format!("Method not found: {}", request.method),
            data: None,
        }),
    };

    match result {
        Ok(result) => JsonRpcResponse {
            jsonrpc: "2.0".to_string(),
            id,
            result: Some(result),
            error: None,
        },
        Err(error) => JsonRpcResponse {
            jsonrpc: "2.0".to_string(),
            id,
            result: None,
            error: Some(error),
        },
    }
}

// ============================================================================
// Main Entry Point
// ============================================================================

fn main() {
    eprintln!("desktop-mcp v{} starting...", env!("CARGO_PKG_VERSION"));

    // Transport selection.
    //
    // stdio (default) can only ever run as a child of the MCP client, and when
    // that client is a system LaunchDaemon the whole tree lives outside the
    // user's GUI session -- where macOS refuses to return other applications'
    // window content to a screenshot, regardless of the Screen Recording
    // grant. --http lets the server run as a LaunchAgent in gui/<uid> instead,
    // where capture works, and the client connects over loopback.
    let args: Vec<String> = std::env::args().collect();
    if let Some(pos) = args.iter().position(|a| a == "--http") {
        let addr = args
            .get(pos + 1)
            .cloned()
            .unwrap_or_else(|| "127.0.0.1:8777".to_string());
        run_http(&addr);
        return;
    }

    run_stdio();
}

fn run_stdio() {
    let stdin = io::stdin();
    let mut stdout = io::stdout();

    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(e) => {
                eprintln!("Error reading stdin: {}", e);
                continue;
            }
        };

        if line.trim().is_empty() {
            continue;
        }

        let request: JsonRpcRequest = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("Error parsing JSON: {} - line: {}", e, line);
                continue;
            }
        };

        let response = handle_request(&request);
        let response_json = serde_json::to_string(&response).unwrap();

        writeln!(stdout, "{}", response_json).unwrap();
        stdout.flush().unwrap();
    }
}

// ============================================================================
// HTTP transport (streamable-http over loopback)
//
// Speaks the same JSON-RPC as the stdio path, one request per POST, one JSON
// response per call. Enough for Lex's HttpTransport, which posts
// application/json and reads application/json back.
// ============================================================================

fn run_http(addr: &str) {
    use std::net::TcpListener;

    let listener = match TcpListener::bind(addr) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("desktop-mcp: failed to bind {}: {}", addr, e);
            std::process::exit(1);
        }
    };

    eprintln!("desktop-mcp http listening on http://{}/mcp", addr);

    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                thread::spawn(move || {
                    if let Err(e) = handle_http(s) {
                        eprintln!("desktop-mcp http: connection error: {}", e);
                    }
                });
            }
            Err(e) => eprintln!("desktop-mcp http: accept error: {}", e),
        }
    }
}

fn handle_http(mut stream: std::net::TcpStream) -> io::Result<()> {
    use std::io::Read;

    stream.set_read_timeout(Some(Duration::from_secs(30)))?;

    // Read headers, stopping at the blank line.
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Ok(()); // client closed without a request
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(p) = find_subslice(&buf, b"\r\n\r\n") {
            break p + 4;
        }
        if buf.len() > 64 * 1024 {
            return Ok(()); // absurd header block; drop it
        }
    };

    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default().to_string();

    let mut content_length = 0usize;
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            if key.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }

    let mut body = buf[head_end..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }

    let method = request_line.split_whitespace().next().unwrap_or("");

    // Health probe: lets a supervisor (or a human with curl) tell a live
    // server from a listening-but-broken one without speaking JSON-RPC.
    if method == "GET" {
        return respond(&mut stream, "200 OK", "text/plain", "desktop-mcp ok");
    }

    if method != "POST" {
        return respond(&mut stream, "405 Method Not Allowed", "text/plain", "POST only");
    }

    let text = String::from_utf8_lossy(&body).to_string();
    let request: JsonRpcRequest = match serde_json::from_str(&text) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("desktop-mcp http: bad JSON: {} - body: {}", e, text);
            return respond(&mut stream, "400 Bad Request", "text/plain", "bad json-rpc body");
        }
    };

    // A notification carries no id and expects no reply body.
    if request.id.is_none() {
        return respond(&mut stream, "202 Accepted", "text/plain", "");
    }

    let response = handle_request(&request);
    let json = serde_json::to_string(&response).unwrap_or_else(|_| "{}".to_string());
    respond(&mut stream, "200 OK", "application/json", &json)
}

fn respond(
    stream: &mut std::net::TcpStream,
    status: &str,
    content_type: &str,
    body: &str,
) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        status,
        content_type,
        body.len(),
        body
    )?;
    stream.flush()
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    // --- capture scaling ---------------------------------------------------

    #[test]
    fn fit_preserves_aspect_when_one_axis_binds() {
        // 1950x1196 into 1280x720: height binds, width must follow.
        let (tw, th) = fit_size(1950, 1196, 1280, 720);
        assert_eq!((tw, th), (1174, 720));
        // The old behaviour stretched to exactly the max dimensions; this
        // assertion is the known-bad side of the check.
        assert_ne!((tw, th), (1280, 720));
        let source = 1950.0 / 1196.0;
        let result = tw as f64 / th as f64;
        assert!((source - result).abs() < 0.01, "aspect drifted: {source} vs {result}");
    }

    #[test]
    fn fit_preserves_aspect_fullscreen_into_4_3_box() {
        // A 16:9 screen into a 900x600 box: the old resize() returned
        // exactly 900x600, anisotropically squashing 16:9 into 3:2.
        let (tw, th) = fit_size(2560, 1440, 900, 600);
        assert_eq!((tw, th), (900, 506));
        assert_ne!((tw, th), (900, 600));
    }

    #[test]
    fn fit_is_identity_when_already_within_bounds() {
        assert_eq!(fit_size(800, 600, 1280, 720), (800, 600));
        assert_eq!(fit_size(1280, 720, 1280, 720), (1280, 720));
    }

    #[test]
    fn fit_square_limited_by_height() {
        assert_eq!(fit_size(2000, 2000, 1000, 500), (500, 500));
    }

    // --- keyboard streams --------------------------------------------------

    #[test]
    fn tap_stream_carries_modifier_state_on_every_event() {
        let stream = build_tap_stream(Key::KeyS, &[Key::MetaLeft]);
        assert_eq!(
            stream,
            vec![
                KbEvent { code: 55, down: true, flags: MOD_COMMAND },
                KbEvent { code: 1, down: true, flags: MOD_COMMAND },
                KbEvent { code: 1, down: false, flags: MOD_COMMAND },
                KbEvent { code: 55, down: false, flags: 0 },
            ]
        );
        // The old rdev path posted every event flagless: a client reading the
        // flags field saw a cmd-down claiming no modifier and a cmd-up still
        // claiming cmd. These assertions fail against that behaviour.
    }

    #[test]
    fn tap_stream_releases_modifiers_in_reverse_order() {
        let stream = build_tap_stream(Key::KeyS, &[Key::ShiftLeft, Key::MetaLeft]);
        assert_eq!(stream[0], KbEvent { code: 56, down: true, flags: MOD_SHIFT });
        assert_eq!(stream[1], KbEvent { code: 55, down: true, flags: MOD_SHIFT | MOD_COMMAND });
        assert_eq!(stream[2], KbEvent { code: 1, down: true, flags: MOD_SHIFT | MOD_COMMAND });
        assert_eq!(stream[3], KbEvent { code: 1, down: false, flags: MOD_SHIFT | MOD_COMMAND });
        assert_eq!(stream[4], KbEvent { code: 55, down: false, flags: MOD_SHIFT });
        assert_eq!(stream[5], KbEvent { code: 56, down: false, flags: 0 });
        assert_eq!(stream.len(), 6);
    }

    #[test]
    fn fkey_stream_ends_with_fn_clearing_tap() {
        // Measured 2026-12-05: any F-row event latches the system fn bit
        // regardless of the event's flags, and only an explicit fn tap
        // clears it. Without the trailing pair the bit persists into every
        // later keystroke (fn+delete, fn+arrows).
        let bare = build_tap_stream(Key::F10, &[]);
        assert_eq!(
            bare,
            vec![
                KbEvent { code: 109, down: true, flags: 0 },
                KbEvent { code: 109, down: false, flags: 0 },
                KbEvent { code: 63, down: true, flags: 0 },
                KbEvent { code: 63, down: false, flags: 0 },
            ]
        );
        let chorded = build_tap_stream(Key::F10, &[Key::MetaLeft]);
        assert_eq!(chorded[chorded.len() - 2], KbEvent { code: 63, down: true, flags: 0 });
        assert_eq!(chorded[chorded.len() - 1], KbEvent { code: 63, down: false, flags: 0 });
    }

    #[test]
    fn non_function_key_gets_no_fn_clear() {
        let stream = build_tap_stream(Key::KeyA, &[]);
        assert!(!stream.iter().any(|e| e.code == 63));
        let shifted = build_tap_stream(Key::KeyS, &[Key::ShiftLeft]);
        assert!(!shifted.iter().any(|e| e.code == 63));
    }

    #[test]
    fn type_stream_shifts_uppercase_and_clears_it() {
        assert_eq!(
            build_type_char_stream(0, true),
            vec![
                KbEvent { code: 56, down: true, flags: MOD_SHIFT },
                KbEvent { code: 0, down: true, flags: MOD_SHIFT },
                KbEvent { code: 0, down: false, flags: MOD_SHIFT },
                KbEvent { code: 56, down: false, flags: 0 },
            ]
        );
        assert_eq!(
            build_type_char_stream(0, false),
            vec![
                KbEvent { code: 0, down: true, flags: 0 },
                KbEvent { code: 0, down: false, flags: 0 },
            ]
        );
    }

    // --- keycode table -----------------------------------------------------

    #[test]
    fn keycode_table_spots() {
        assert_eq!(mac_code(Key::KeyA), Some(0));
        assert_eq!(mac_code(Key::KeyS), Some(1));
        assert_eq!(mac_code(Key::MetaLeft), Some(55));
        assert_eq!(mac_code(Key::ShiftLeft), Some(56));
        assert_eq!(mac_code(Key::F10), Some(109));
        assert_eq!(mac_code(Key::Return), Some(36));
        assert_eq!(mac_code(Key::Space), Some(49));
        assert_eq!(mac_code(Key::Escape), Some(53));
        // rdev 0.5.3's macos backend maps none of these five; key_tap on them
        // failed with SimulateError before this table existed.
        assert_eq!(mac_code(Key::Delete), Some(117));
        assert_eq!(mac_code(Key::Home), Some(115));
        assert_eq!(mac_code(Key::End), Some(119));
        assert_eq!(mac_code(Key::PageUp), Some(116));
        assert_eq!(mac_code(Key::PageDown), Some(121));
    }

    #[test]
    fn function_keys_recognised() {
        assert!(is_function_key(&Key::F1));
        assert!(is_function_key(&Key::F12));
        assert!(!is_function_key(&Key::KeyA));
        assert!(!is_function_key(&Key::CapsLock));
        assert!(!is_function_key(&Key::MetaLeft));
    }

    #[test]
    fn every_parseable_key_has_a_code() {
        // A key that parses but has no Apple code is a silent failure waiting
        // to happen; the stream builder drops it and the tap succeeds having
        // typed nothing.
        for name in [
            "a", "z", "0", "9", "enter", "tab", "space", "backspace", "delete", "escape", "up",
            "down", "left", "right", "home", "end", "pageup", "pagedown", "f1", "f12", "capslock",
            "shift", "control", "alt", "meta", "minus", "equal", "leftbracket", "rightbracket",
            "backslash", "semicolon", "quote", "comma", "dot", "slash", "backquote",
        ] {
            let key = parse_key(name).unwrap_or_else(|| panic!("{} did not parse", name));
            assert!(mac_code(key).is_some(), "{} parsed but has no keycode", name);
        }
    }
}
