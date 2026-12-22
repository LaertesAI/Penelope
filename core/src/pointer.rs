//! The pointer of the person's desktop, without a helper program where the system has an API.
//!
//! This file uses only `std`, so it compiles alone (`rustc --crate-type lib --emit=metadata --target T pointer.rs`).
//!
//! Coordinates. `x` and `y` of the `cursor` tool are in the global space of the desktop the pointer lives in:
//!
//! | System | Space of x, y |
//! |---|---|
//! | Windows | physical pixels of the virtual screen; origin is the top left of the primary monitor, a monitor to its left or above has negative values; the thread runs per-monitor DPI aware, so a scaled monitor is not stretched |
//! | macOS | points of the global display space (CoreGraphics); origin is the top left of the main display; a Retina monitor counts 2 pixels per point |
//! | Hyprland, Sway | logical layout pixels (physical pixels divided by the monitor scale) of the whole layout |
//! | X11 | pixels of the root window |
//!
//! A pixel from a capture of one monitor is local to that monitor: `monitor_to_global` adds the monitor's origin, and
//! `physical_to_logical` divides by its scale.

#![allow(dead_code)]

/// One monitor in the layout of the compositor: origin and size in logical pixels, and the scale (2.0 for 200 %).
#[derive(Clone, Debug, PartialEq)]
pub struct Monitor {
    pub name: String,
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
    pub scale: f64,
}

/// A pixel of one monitor's own picture (physical pixels, origin at the monitor's top left) as a global logical pixel.
pub fn monitor_to_global(m: &Monitor, px: i64, py: i64) -> (i64, i64) {
    let (lx, ly) = physical_to_logical(px, py, m.scale);
    (m.x + lx, m.y + ly)
}

/// Physical pixels to logical ones for a scale of 1.0 or more. A bad scale (0, negative, NaN) counts as 1.0.
pub fn physical_to_logical(px: i64, py: i64, scale: f64) -> (i64, i64) {
    let s = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    ((px as f64 / s).round() as i64, (py as f64 / s).round() as i64)
}

/// The monitor that holds a global logical pixel, if any.
pub fn monitor_at(list: &[Monitor], x: i64, y: i64) -> Option<&Monitor> {
    list.iter().find(|m| x >= m.x && x < m.x + m.width && y >= m.y && y < m.y + m.height)
}

/// Finds a monitor by name or by its index in the list.
pub fn find_monitor<'a>(list: &'a [Monitor], key: &str) -> Option<&'a Monitor> {
    let key = key.trim();
    list.iter().find(|m| m.name == key).or_else(|| key.parse::<usize>().ok().and_then(|i| list.get(i)))
}

/// The pieces of `hyprctl monitors -j` and `swaymsg -t get_outputs` that matter, read without a JSON crate: each object
/// of the array is searched for its keys. Hyprland holds the size in physical pixels and the scale beside it, so the
/// logical size is width / scale; Sway reports `rect` in logical pixels already.
pub fn parse_monitors(json: &str, sway: bool) -> Vec<Monitor> {
    let mut out = Vec::new();
    for obj in objects(json) {
        let name = string_of(&obj, "name").unwrap_or_default();
        if sway {
            let rect = match obj.find("\"rect\"") { Some(i) => obj[i..].to_string(), None => continue };
            let (x, y, w, h) = (number(&rect, "x"), number(&rect, "y"), number(&rect, "width"), number(&rect, "height"));
            if let (Some(x), Some(y), Some(w), Some(h)) = (x, y, w, h) {
                out.push(Monitor { name, x: x as i64, y: y as i64, width: w as i64, height: h as i64, scale: number(&obj, "scale").unwrap_or(1.0) });
            }
        } else if let (Some(x), Some(y), Some(w), Some(h)) = (number(&obj, "x"), number(&obj, "y"), number(&obj, "width"), number(&obj, "height")) {
            let scale = number(&obj, "scale").filter(|s| *s > 0.0).unwrap_or(1.0);
            out.push(Monitor { name, x: x as i64, y: y as i64, width: (w / scale).round() as i64, height: (h / scale).round() as i64, scale });
        }
    }
    out
}

/// The top-level `{...}` objects of a JSON array, as text.
fn objects(json: &str) -> Vec<String> {
    let (mut out, mut depth, mut start, mut in_str, mut esc) = (Vec::new(), 0usize, 0usize, false, false);
    for (i, c) in json.char_indices() {
        if in_str {
            if esc { esc = false } else if c == '\\' { esc = true } else if c == '"' { in_str = false }
            continue;
        }
        match c {
            '"' => in_str = true,
            '{' => {
                if depth == 0 { start = i }
                depth += 1;
            }
            '}' if depth > 0 => {
                depth -= 1;
                if depth == 0 { out.push(json[start..=i].to_string()) }
            }
            _ => {}
        }
    }
    out
}

fn number(obj: &str, key: &str) -> Option<f64> {
    let pat = format!("\"{}\"", key);
    let mut from = 0;
    while let Some(i) = obj[from..].find(&pat) {
        let rest = obj[from + i + pat.len()..].trim_start();
        if let Some(rest) = rest.strip_prefix(':') {
            let rest = rest.trim_start();
            let end = rest.find(|c: char| !(c.is_ascii_digit() || matches!(c, '-' | '.' | 'e' | 'E' | '+'))).unwrap_or(rest.len());
            if end > 0 {
                return rest[..end].parse().ok();
            }
        }
        from += i + pat.len();
    }
    None
}

fn string_of(obj: &str, key: &str) -> Option<String> {
    let pat = format!("\"{}\"", key);
    let i = obj.find(&pat)?;
    let rest = obj[i + pat.len()..].trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
    Some(rest[..rest.find('"')?].to_string())
}

// ---------------------------------------------------------------------------------------------------------------------
// Linux: which program moves the pointer.
// ---------------------------------------------------------------------------------------------------------------------

/// What the session offers, as plain booleans, so the choice is one pure function.
#[derive(Clone, Debug, Default)]
pub struct LinuxEnv {
    pub wayland: bool,
    pub x11: bool,
    pub hyprland: bool,
    pub sway: bool,
    /// Lowercase `XDG_CURRENT_DESKTOP`.
    pub desktop: String,
    pub hyprctl: bool,
    pub swaymsg: bool,
    pub xdotool: bool,
    pub ydotool: bool,
    pub helper: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinuxChoice {
    Hyprctl,
    Swaymsg,
    Ydotool,
    UinputHelper,
    Xdotool,
    Missing(String),
}

impl LinuxChoice {
    pub fn name(&self) -> &str {
        match self {
            LinuxChoice::Hyprctl => "hyprctl (Hyprland)",
            LinuxChoice::Swaymsg => "swaymsg (Sway)",
            LinuxChoice::Ydotool => "ydotool",
            LinuxChoice::UinputHelper => "the uinput helper",
            LinuxChoice::Xdotool => "xdotool",
            LinuxChoice::Missing(_) => "none",
        }
    }
}

pub fn linux_choice(e: &LinuxEnv) -> LinuxChoice {
    if e.wayland {
        if e.hyprland && e.hyprctl {
            return LinuxChoice::Hyprctl;
        }
        if e.sway && e.swaymsg {
            return LinuxChoice::Swaymsg;
        }
        if e.ydotool {
            return LinuxChoice::Ydotool;
        }
        if e.helper {
            return LinuxChoice::UinputHelper;
        }
        if e.x11 && e.xdotool {
            return LinuxChoice::Xdotool;          // XWayland: the pointer moves only over X windows
        }
        let who = if e.desktop.contains("gnome") { "GNOME" } else if e.desktop.contains("kde") || e.desktop.contains("plasma") { "KDE Plasma" } else { "This Wayland compositor" };
        return LinuxChoice::Missing(format!(
            "{} has no pointer interface for programs. Install ydotool and start ydotoold, or run: penelope input install && penelope input enable. Or set cursor.command.", who));
    }
    if e.xdotool {
        return LinuxChoice::Xdotool;
    }
    if e.ydotool {
        return LinuxChoice::Ydotool;
    }
    LinuxChoice::Missing("No X11 pointer program. Install xdotool, or set cursor.command.".to_string())
}

// ---------------------------------------------------------------------------------------------------------------------
// Windows: user32 directly.
// ---------------------------------------------------------------------------------------------------------------------

#[cfg(windows)]
pub mod win {
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct MouseInput {
        dx: i32,
        dy: i32,
        mouse_data: u32,
        flags: u32,
        time: u32,
        extra: usize,
    }

    #[repr(C)]
    struct Input {
        kind: u32,
        mi: MouseInput,
    }

    const INPUT_MOUSE: u32 = 0;
    const LEFTDOWN: u32 = 0x0002;
    const LEFTUP: u32 = 0x0004;
    /// DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2
    const PER_MONITOR_V2: isize = -4;

    #[link(name = "user32")]
    extern "system" {
        fn SetThreadDpiAwarenessContext(context: isize) -> isize;
        fn SetCursorPos(x: i32, y: i32) -> i32;
        fn GetCursorPos(p: *mut Point) -> i32;
        fn SendInput(count: u32, inputs: *const Input, size: i32) -> u32;
    }

    /// Keeps the thread per-monitor DPI aware until it drops, so the numbers are physical pixels on every monitor.
    struct Aware(isize);
    impl Aware {
        fn new() -> Aware {
            Aware(unsafe { SetThreadDpiAwarenessContext(PER_MONITOR_V2) })
        }
    }
    impl Drop for Aware {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe { SetThreadDpiAwarenessContext(self.0) };
            }
        }
    }

    pub fn position() -> Option<(i64, i64)> {
        let _aware = Aware::new();
        let mut p = Point::default();
        if unsafe { GetCursorPos(&mut p) } != 0 { Some((p.x as i64, p.y as i64)) } else { None }
    }

    pub fn move_to(x: i64, y: i64) -> Result<(), String> {
        let (xi, yi) = (i32::try_from(x).map_err(|_| "x is out of range".to_string())?, i32::try_from(y).map_err(|_| "y is out of range".to_string())?);
        let _aware = Aware::new();
        if unsafe { SetCursorPos(xi, yi) } != 0 {
            Ok(())
        } else {
            Err("SetCursorPos failed. A window of a program that runs as administrator or a locked screen blocks the pointer (UIPI).".to_string())
        }
    }

    fn button(flags: u32) -> Input {
        Input { kind: INPUT_MOUSE, mi: MouseInput { dx: 0, dy: 0, mouse_data: 0, flags, time: 0, extra: 0 } }
    }

    /// A left click at the current position: one SendInput with press and release.
    pub fn click() -> Result<(), String> {
        let inputs = [button(LEFTDOWN), button(LEFTUP)];
        let sent = unsafe { SendInput(2, inputs.as_ptr(), std::mem::size_of::<Input>() as i32) };
        if sent == 2 { Ok(()) } else { Err(format!("SendInput sent {} of 2 events. A program that runs as administrator blocks input from this one (UIPI).", sent)) }
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// macOS: CoreGraphics directly.
// ---------------------------------------------------------------------------------------------------------------------

#[cfg(target_os = "macos")]
pub mod mac {
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    const MOUSE_MOVED: u32 = 5;
    const LEFT_DOWN: u32 = 1;
    const LEFT_UP: u32 = 2;
    const HID_TAP: u32 = 0;
    const BUTTON_LEFT: u32 = 0;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventCreateMouseEvent(source: *const c_void, kind: u32, pos: CGPoint, button: u32) -> *mut c_void;
        fn CGEventPost(tap: u32, event: *mut c_void);
        fn CGWarpMouseCursorPosition(p: CGPoint) -> i32;
        fn CGEventCreate(source: *const c_void) -> *mut c_void;
        fn CGEventGetLocation(event: *mut c_void) -> CGPoint;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(p: *const c_void);
    }
    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> u8;
    }

    /// True when the program that runs Penelope has the Accessibility right. Without it macOS drops posted events.
    pub fn trusted() -> bool {
        unsafe { AXIsProcessTrusted() != 0 }
    }

    pub const NEEDS_ACCESSIBILITY: &str = "macOS blocks the pointer. Open System Settings, Privacy & Security, Accessibility, and allow the program that runs Penelope (Terminal, iTerm or Penelope Desktop). Then try again.";

    fn post(kind: u32, p: CGPoint) -> Result<(), String> {
        unsafe {
            let ev = CGEventCreateMouseEvent(std::ptr::null(), kind, p, BUTTON_LEFT);
            if ev.is_null() {
                return Err("CGEventCreateMouseEvent returned nothing".to_string());
            }
            CGEventPost(HID_TAP, ev);
            CFRelease(ev as *const c_void);
        }
        Ok(())
    }

    pub fn position() -> Option<(i64, i64)> {
        unsafe {
            let ev = CGEventCreate(std::ptr::null());
            if ev.is_null() {
                return None;
            }
            let p = CGEventGetLocation(ev);
            CFRelease(ev as *const c_void);
            Some((p.x.round() as i64, p.y.round() as i64))
        }
    }

    pub fn move_to(x: i64, y: i64) -> Result<(), String> {
        if !trusted() {
            return Err(NEEDS_ACCESSIBILITY.to_string());
        }
        let p = CGPoint { x: x as f64, y: y as f64 };
        if unsafe { CGWarpMouseCursorPosition(p) } != 0 {
            return Err("CGWarpMouseCursorPosition failed".to_string());
        }
        post(MOUSE_MOVED, p)            // the warp moves the arrow; the event lets hover states notice it
    }

    pub fn click() -> Result<(), String> {
        if !trusted() {
            return Err(NEEDS_ACCESSIBILITY.to_string());
        }
        let (x, y) = position().ok_or("the pointer position is unknown")?;
        let p = CGPoint { x: x as f64, y: y as f64 };
        post(LEFT_DOWN, p)?;
        post(LEFT_UP, p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HYPR: &str = r#"[{"id":0,"name":"DP-1","width":3840,"height":2160,"x":0,"y":0,"scale":2.00,"transform":0,"focused":true},
        {"id":1,"name":"HDMI-A-1","width":1920,"height":1080,"x":1920,"y":0,"scale":1.00,"transform":0}]"#;
    const SWAY: &str = r#"[{"name":"eDP-1","scale":1.5,"rect":{"x":0,"y":0,"width":1280,"height":720}},{"name":"DP-2","scale":1.0,"rect":{"x":1280,"y":-200,"width":1920,"height":1080}}]"#;

    #[test]
    fn monitors_are_read_from_hyprland_and_sway_in_logical_pixels() {
        let h = parse_monitors(HYPR, false);
        assert_eq!(h.len(), 2);
        assert_eq!((h[0].width, h[0].height, h[0].scale), (1920, 1080, 2.0), "3840 physical at scale 2 is 1920 logical");
        assert_eq!((h[1].x, h[1].width), (1920, 1920));
        let s = parse_monitors(SWAY, true);
        assert_eq!((s[1].x, s[1].y, s[1].width), (1280, -200, 1920));
        assert_eq!(s[0].scale, 1.5);
        assert!(parse_monitors("[]", false).is_empty() && parse_monitors("not json", true).is_empty());
    }

    #[test]
    fn a_pixel_of_a_scaled_monitor_becomes_a_global_logical_pixel() {
        let h = parse_monitors(HYPR, false);
        assert_eq!(monitor_to_global(&h[0], 3000, 1000), (1500, 500), "scale 2 halves the pixel");
        assert_eq!(monitor_to_global(&h[1], 100, 50), (2020, 50), "the second monitor starts at x 1920");
        assert_eq!(physical_to_logical(150, 90, 1.5), (100, 60));
        assert_eq!(physical_to_logical(10, 10, 0.0), (10, 10), "a bad scale counts as 1");
        assert_eq!(monitor_at(&h, 1925, 10).map(|m| m.name.as_str()), Some("HDMI-A-1"));
        assert!(monitor_at(&h, 5000, 5).is_none());
        assert_eq!(find_monitor(&h, "1").map(|m| m.name.as_str()), Some("HDMI-A-1"));
        assert_eq!(find_monitor(&h, "DP-1").map(|m| m.scale), Some(2.0));
    }

    fn env(f: impl FnOnce(&mut LinuxEnv)) -> LinuxChoice {
        let mut e = LinuxEnv::default();
        f(&mut e);
        linux_choice(&e)
    }

    #[test]
    fn every_linux_session_gets_one_pointer_program_or_a_named_missing_piece() {
        assert_eq!(env(|e| { e.wayland = true; e.hyprland = true; e.hyprctl = true; e.xdotool = true; }), LinuxChoice::Hyprctl);
        assert_eq!(env(|e| { e.wayland = true; e.sway = true; e.swaymsg = true; e.ydotool = true; }), LinuxChoice::Swaymsg);
        assert_eq!(env(|e| { e.wayland = true; e.desktop = "gnome".into(); e.ydotool = true; }), LinuxChoice::Ydotool);
        assert_eq!(env(|e| { e.wayland = true; e.desktop = "kde".into(); e.helper = true; }), LinuxChoice::UinputHelper);
        assert_eq!(env(|e| { e.wayland = true; e.x11 = true; e.xdotool = true; }), LinuxChoice::Xdotool);
        match env(|e| { e.wayland = true; e.desktop = "gnome".into(); }) {
            LinuxChoice::Missing(m) => assert!(m.contains("GNOME") && m.contains("ydotool") && m.contains("penelope input install"), "{}", m),
            other => panic!("{:?}", other),
        }
        match env(|e| { e.wayland = true; e.desktop = "kde".into(); }) {
            LinuxChoice::Missing(m) => assert!(m.contains("KDE Plasma"), "{}", m),
            other => panic!("{:?}", other),
        }
        assert_eq!(env(|e| { e.x11 = true; e.xdotool = true; e.ydotool = true; }), LinuxChoice::Xdotool);
        assert_eq!(env(|e| { e.ydotool = true; }), LinuxChoice::Ydotool);
        assert!(matches!(env(|_| {}), LinuxChoice::Missing(m) if m.contains("xdotool")));
    }
}
