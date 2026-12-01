//! A probe for the Mac app's stuck cursor (Curtis, 2026-11-29: in 0.7.8 the cursor still sticks -
//! the system arrow, or a zoom, or a hand, held while the page under it asks for another).
//!
//! WebKit sets the cursor in the app's own process, in `PageClientImpl::setCursor`
//! (Source/WebKit/UIProcess/mac/PageClientImplMac.mm), and refuses - silently - unless all of
//! these hold:
//!
//!   1. the web view's window is the key window;
//!   2. `[NSApp _cursorRectCursor]` is nil - no AppKit cursor rect is in charge;
//!   3. `[NSCursor currentCursor]` isn't already the one asked for;
//!   4. the frontmost window under the mouse is the web view's (`windowNumberAtPoint`);
//!   5. a hit test of the content view at the mouse lands in the web view (the guard WebKit added
//!      in 2026-05, bug 315425).
//!
//! Safari runs the same code and its cursor follows, so one of these differs in the app. This
//! reads each of them ten times a second, on the main thread, and prints a line whenever the
//! answer changes - so hovering until the cursor sticks shows which one said no. Only with
//! `RINGTOME_CURSOR_PROBE=1` in the environment; otherwise it does nothing at all.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use core_foundation::base::{CFType, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionary;
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use core_graphics::window::{copy_window_info, kCGNullWindowID, kCGWindowListOptionAll};

use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2::{class, msg_send, sel, Encode, Encoding};

#[repr(C)]
#[derive(Clone, Copy)]
struct Point {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Size {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Rect {
    origin: Point,
    size: Size,
}

// SAFETY: each is laid out as AppKit's CGPoint, CGSize and CGRect (two f64s; a point and a size).
unsafe impl Encode for Point {
    const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
}
unsafe impl Encode for Size {
    const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
}
unsafe impl Encode for Rect {
    const ENCODING: Encoding = Encoding::Struct("CGRect", &[Point::ENCODING, Size::ENCODING]);
}

/// The page's half, for the initialization script: whether the page's main thread stalls, whether
/// mouse moves reach it, and which cursor the element under the mouse asks for. WebKit sends a
/// cursor on every mouse move the page handles (WebCore's EventHandler::updateCursor - no
/// "unchanged" check), and holds new mouse moves back until the page has handled the last, so a
/// stuck cursor with every check above passing is either a page too busy to handle moves, or a
/// cursor asked for that never became one. It reports by fetching `/cursor-probe?...` from the
/// node, whose request log prints in the same terminal: a 404, read for its query.
pub fn page_script() -> &'static str {
    if std::env::var_os("RINGTOME_CURSOR_PROBE").is_none() {
        return "";
    }
    r#"(() => {
    const t0 = performance.now();
    const report = (what, v) => fetch('/cursor-probe?' + new URLSearchParams({ what, v, moves, at: ((performance.now() - t0) / 1000).toFixed(1) }), { cache: 'no-store' }).catch(() => {});
    let moves = 0, reported = 0, wants = '', tick = performance.now();
    // A stall: a 50 ms timer that came late, i.e. the main thread was busy that long. Only while
    // the page had focus at both ends: a window going out of view (a Space switch) has its timers
    // throttled, which is lateness, not work.
    let focused = document.hasFocus();
    setInterval(() => {
        const now = performance.now();
        const focusedNow = document.hasFocus() && !document.hidden;
        if (focused && focusedNow && now - tick > 300) report('stall-ms', Math.round(now - tick));
        focused = focusedNow;
        tick = now;
    }, 50);
    // Moves reaching the page, at most once a second while they come.
    setInterval(() => { if (moves !== reported) { reported = moves; report('moves', moves); } }, 1000);
    addEventListener('mousemove', (e) => {
        moves += 1;
        const el = document.elementFromPoint(e.clientX, e.clientY);
        const css = el ? getComputedStyle(el).cursor : 'none-under-mouse';
        // `... 6 6, zoom-in` - a pixel cursor by its hotspot and the keyword it stands in for.
        const m = css.match(/(\d+) (\d+), ([\w-]+)\s*$/);
        const name = m ? `pixel-${m[3]}-${m[1]}-${m[2]}` : css.slice(0, 40);
        if (name !== wants) { wants = name; report('wants', name); }
    }, true);
})();"#
}

/// The wall clock as the node's log writes it (UTC, to the millisecond), so a line of the probe
/// lines up with the page's `/cursor-probe?` requests in the same terminal.
fn wall_clock() -> String {
    let now =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let s = now.as_secs() % 86_400;
    format!("{:02}:{:02}:{:02}.{:03}Z", s / 3600, s / 60 % 60, s % 60, now.subsec_millis())
}

/// `[NSCursor set]` as it was, before the probe wrapped it.
static ORIGINAL_SET: std::sync::OnceLock<Imp> = std::sync::OnceLock::new();

thread_local! {
    /// The shape last set, and how many sets there have been.
    static LAST_SET: std::cell::RefCell<(String, u64)> = const { std::cell::RefCell::new((String::new(), 0)) };
}

/// Every cursor this process puts up passes here - WebKit's, AppKit's - and is printed when its
/// shape differs from the last one set: what was actually applied, and when, beside what the page
/// asked for. The sampled lines can't tell a wrong cursor from a late one or none at all; this can.
unsafe extern "C-unwind" fn logging_set(this: *mut AnyObject, cmd: Sel) {
    let shape = cursor_name(this);
    LAST_SET.with(|last| {
        let mut last = last.borrow_mut();
        last.1 += 1;
        if last.0 != shape {
            eprintln!("cursor probe {} SET [{shape}] ({} sets so far)", wall_clock(), last.1);
            last.0 = shape;
        }
    });
    if let Some(original) = ORIGINAL_SET.get() {
        // SAFETY: the method's own implementation, with the signature it was registered with.
        let original: unsafe extern "C-unwind" fn(*mut AnyObject, Sel) =
            std::mem::transmute(*original);
        original(this, cmd);
    }
}

/// Wrap `[NSCursor set]` with `logging_set`. On the main thread, before any cursor is shown.
fn hook_cursor_set() {
    let Some(method) = class!(NSCursor).instance_method(sel!(set)) else {
        eprintln!("cursor probe: NSCursor has no -set to watch");
        return;
    };
    // SAFETY: `logging_set` takes what -set takes (self and its selector) and calls the original.
    let original = unsafe {
        let imp: Imp =
            std::mem::transmute(logging_set as unsafe extern "C-unwind" fn(*mut AnyObject, Sel));
        method.set_implementation(imp)
    };
    let _ = ORIGINAL_SET.set(original);
}

/// Start the probe on `ns_window` (the main window's NSWindow, as Tauri hands it over), if the
/// environment asks for it.
pub fn start(app: tauri::AppHandle, ns_window: usize) {
    if std::env::var_os("RINGTOME_CURSOR_PROBE").is_none() {
        return;
    }
    eprintln!(
        "cursor probe: on - hover until the cursor sticks; a line prints when anything changes"
    );
    hook_cursor_set();
    let last = Arc::new(Mutex::new(String::new()));
    let began = Instant::now();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(100));
        let last = last.clone();
        let sent = app.run_on_main_thread(move || {
            // SAFETY: on the main thread, as AppKit wants; `ns_window` is the main window, which
            // lives as long as the app (closing it hides it).
            // Printed when anything but the running count has changed: the count moves on every
            // new cursor, which would print ten lines a second while the mouse moves.
            let (line, changes) = unsafe { read(ns_window as *mut AnyObject) };
            let mut last = last.lock().unwrap();
            if *last != line {
                let at = began.elapsed().as_secs_f64();
                eprintln!(
                    "cursor probe {} ({at:.1}s), {changes} cursor changes so far: {line}",
                    wall_clock()
                );
                *last = line;
            }
        });
        if sent.is_err() {
            return; // the app is gone
        }
    });
}

/// Whose window `number` is, as the window server tells it: the app, its layer (0 is an ordinary
/// window; higher floats above), its alpha, whether it is on screen, and where (top-left origin).
fn describe_window(number: isize) -> String {
    // Every window, picked out by number: asking for the one window alone
    // (kCGWindowListOptionIncludingWindow) answered with an empty list here.
    let Some(windows) = copy_window_info(kCGWindowListOptionAll, kCGNullWindowID) else {
        return "unknown".into();
    };
    let found = windows.iter().find_map(|entry| {
        // SAFETY: each entry of the window list is a CFDictionary, borrowed from the array.
        let info: CFDictionary<CFString, CFType> =
            unsafe { CFDictionary::wrap_under_get_rule(*entry as _) };
        let n = info
            .find(CFString::from_static_string("kCGWindowNumber"))
            .and_then(|v| v.downcast::<CFNumber>())
            .and_then(|n| n.to_i64());
        (n == Some(number as i64)).then_some(info)
    });
    let Some(info) = found else {
        return "gone".into();
    };
    let get = |key: &'static str| info.find(CFString::from_static_string(key)).map(|v| v.clone());
    let text = |key| get(key).and_then(|v| v.downcast::<CFString>()).map(|s| s.to_string());
    let number_of =
        |v: Option<CFType>| v.and_then(|v| v.downcast::<CFNumber>()).and_then(|n| n.to_f64());
    let onscreen = get("kCGWindowIsOnscreen")
        .and_then(|v| v.downcast::<CFBoolean>())
        .map(bool::from)
        .unwrap_or(false);
    let bounds = get("kCGWindowBounds")
        .and_then(|v| v.downcast::<CFDictionary>())
        .map(|b| {
            // SAFETY: the bounds are a dictionary of CFString to CFNumber.
            let b: CFDictionary<CFString, CFType> =
                unsafe { CFDictionary::wrap_under_get_rule(b.as_concrete_TypeRef()) };
            let n = |k: &'static str| {
                number_of(b.find(CFString::from_static_string(k)).map(|v| v.clone()))
                    .unwrap_or(-1.0)
            };
            format!("{}x{} at {},{}", n("Width"), n("Height"), n("X"), n("Y"))
        })
        .unwrap_or_default();
    format!(
        "{} \"{}\" pid {} layer {} alpha {} onscreen {onscreen} {bounds}",
        text("kCGWindowOwnerName").unwrap_or_default(),
        text("kCGWindowName").unwrap_or_default(),
        number_of(get("kCGWindowOwnerPID")).unwrap_or(-1.0),
        number_of(get("kCGWindowLayer")).unwrap_or(-1.0),
        number_of(get("kCGWindowAlpha")).unwrap_or(-1.0),
    )
}

unsafe fn class_name(object: *mut AnyObject) -> String {
    if object.is_null() {
        return "nil".into();
    }
    let class: &AnyClass = (*object).class();
    class.name().to_string_lossy().into_owned()
}

/// Which cursor `cursor` is: one of AppKit's by name, or an image by its size and hotspot (the
/// page's pixel cursors are 16x16, each with its own hotspot - node/tools/cursors.mjs).
unsafe fn cursor_name(cursor: *mut AnyObject) -> String {
    if cursor.is_null() {
        return "nil".into();
    }
    let named = [
        "arrowCursor",
        "pointingHandCursor",
        "IBeamCursor",
        "openHandCursor",
        "closedHandCursor",
        "crosshairCursor",
        "operationNotAllowedCursor",
        "resizeLeftRightCursor",
        "resizeUpDownCursor",
    ];
    for name in named {
        let selector = objc2::runtime::Sel::register(&std::ffi::CString::new(name).unwrap());
        let responds: bool = msg_send![class!(NSCursor), respondsToSelector: selector];
        if responds {
            let system: *mut AnyObject = msg_send![class!(NSCursor), performSelector: selector];
            if system == cursor {
                return format!("system {name}");
            }
        }
    }
    let image: *mut AnyObject = msg_send![cursor, image];
    let size: Size = msg_send![image, size];
    let hot: Point = msg_send![cursor, hotSpot];
    format!("image {}x{} hotspot {},{}", size.width, size.height, hot.x, hot.y)
}

thread_local! {
    /// Where the mouse was at the last reading (main thread only), to tell moving from still.
    /// The cursor object last seen as the app's current one, and how many times it has changed -
    /// how many cursors this app has set so far, near enough (one reading in ten of a second).
    static LAST_CURSOR: std::cell::Cell<(usize, u64)> = const { std::cell::Cell::new((0, 0)) };
    static LAST_MOUSE: std::cell::Cell<(f64, f64)> = const { std::cell::Cell::new((f64::NAN, f64::NAN)) };
}

/// A cursor by its size and hotspot alone - comparable between the app's cursor and the screen's.
unsafe fn cursor_shape(cursor: *mut AnyObject) -> String {
    if cursor.is_null() {
        return "nil".into();
    }
    let image: *mut AnyObject = msg_send![cursor, image];
    let size: Size = msg_send![image, size];
    let hot: Point = msg_send![cursor, hotSpot];
    format!("{}x{} hotspot {},{}", size.width, size.height, hot.x, hot.y)
}

unsafe fn read(window: *mut AnyObject) -> (String, u64) {
    let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
    let mouse: Point = msg_send![class!(NSEvent), mouseLocation];
    // Moving or still: WebKit only asks for a cursor when the mouse moves over the page, so a
    // wrong cursor while the mouse is still is expected, and while it moves, is the bug.
    let moving = LAST_MOUSE.with(|last| last.replace((mouse.x, mouse.y)) != (mouse.x, mouse.y));
    let motion = if moving { "mouse MOVING" } else { "mouse still" };
    let frame: Rect = msg_send![window, frame];
    let inside = mouse.x >= frame.origin.x
        && mouse.x < frame.origin.x + frame.size.width
        && mouse.y >= frame.origin.y
        && mouse.y < frame.origin.y + frame.size.height;
    if !inside {
        return ("the mouse is outside the window".into(), LAST_CURSOR.with(|last| last.get().1));
    }

    // 1. key window.
    let active: bool = msg_send![app, isActive];
    let key: bool = msg_send![window, isKeyWindow];

    // 2. a cursor rect in charge (a private method: asked only if it answers).
    let responds: bool = msg_send![app, respondsToSelector: sel!(_cursorRectCursor)];
    let rect_cursor = if responds {
        let cursor: *mut AnyObject = msg_send![app, _cursorRectCursor];
        if cursor.is_null() {
            "none".to_string()
        } else {
            cursor_name(cursor)
        }
    } else {
        "(can't ask)".to_string()
    };

    // 3. what is showing: the app's own idea (`currentCursor`, the last one it set), and the
    // window server's (`currentSystemCursor`, what is on the screen). Told apart by size and
    // hotspot, since the system's answer is always a new object.
    let current: *mut AnyObject = msg_send![class!(NSCursor), currentCursor];
    let on_screen: *mut AnyObject = msg_send![class!(NSCursor), currentSystemCursor];
    let changes = LAST_CURSOR.with(|last| {
        let (pointer, count) = last.get();
        let count = if pointer != current as usize { count + 1 } else { count };
        last.set((current as usize, count));
        count
    });

    // 4. the frontmost window under the mouse.
    let ours: isize = msg_send![window, windowNumber];
    let under: isize = msg_send![class!(NSWindow), windowNumberAtPoint: mouse, belowWindowWithWindowNumber: 0isize];

    // 5. the hit test, as WebKit does it.
    let in_window: Point = msg_send![window, convertPointFromScreen: mouse];
    let content: *mut AnyObject = msg_send![window, contentView];
    let frame_view: *mut AnyObject = msg_send![content, superview];
    let null: *mut AnyObject = std::ptr::null_mut();
    let point: Point = msg_send![frame_view, convertPoint: in_window, fromView: null];
    let hit: *mut AnyObject = msg_send![content, hitTest: point];
    let mut in_web_view = false;
    let mut view = hit;
    while !view.is_null() {
        if class_name(view).contains("WKWebView") || class_name(view).contains("WryWebView") {
            in_web_view = true;
            break;
        }
        view = msg_send![view, superview];
    }

    let mut refusals = Vec::new();
    if !key {
        refusals.push("1 not key");
    }
    if rect_cursor != "none" {
        refusals.push("2 cursor rect");
    }
    let in_front = if under == ours {
        String::new()
    } else {
        refusals.push("4 another window on top");
        format!(" [{}]", describe_window(under))
    };
    if !in_web_view {
        refusals.push("5 hit test misses the web view");
    }
    let line = format!(
        "{motion} | app set [{}] | screen shows [{}] | app active {active}, key {key} | cursor rect {rect_cursor} | window under mouse {under}{in_front} (ours {ours}) | hit {} in web view {in_web_view} | WebKit would refuse: {}",
        cursor_name(current),
        cursor_shape(on_screen),
        class_name(hit),
        if refusals.is_empty() { "nothing".to_string() } else { refusals.join(", ") },
    );
    (line, changes)
}
