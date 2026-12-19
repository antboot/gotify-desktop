use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tauri::{Emitter, Manager, State};
use tauri::tray::{TrayIconBuilder, TrayIcon};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::{connect_async, tungstenite::protocol::Message};
use image::GenericImageView;
use std::collections::HashMap;

macro_rules! debug_log {
    ($($arg:tt)*) => {{
        #[cfg(debug_assertions)]
        println!($($arg)*);
    }};
}

// ── macOS: Override constrainFrameRect safely on tao's existing per-window class ──
// tao creates a unique NSWindow subclass per window. We add constrainFrameRect to THAT
// existing class via class_addMethod — NO object_setClass, NO isa change.
// This prevents Stage Manager from pushing the window away from x=0.
#[cfg(target_os = "macos")]
mod macos_window {
    use std::ffi::{c_char, c_void};
    use std::sync::atomic::{AtomicUsize, Ordering};

    // 记录所有由本程序纳管的桌面小组件窗口指针（支持通知窗口、应用盒窗口等）
    static MANAGED_WINS: [AtomicUsize; 4] = [AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0)];

    fn register_managed_win(win: *mut c_void) {
        let w = win as usize;
        if MANAGED_WINS.iter().any(|a| a.load(Ordering::Relaxed) == w) {
            return;
        }
        for a in &MANAGED_WINS {
            if a.compare_exchange(0, w, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                break;
            }
        }
    }

    fn unregister_managed_win(win: *mut c_void) {
        let w = win as usize;
        for a in &MANAGED_WINS {
            let _ = a.compare_exchange(w, 0, Ordering::Relaxed, Ordering::Relaxed);
        }
    }

    #[link(name = "objc", kind = "dylib")]
    extern "C" {
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn object_getClass(obj: *mut c_void) -> *mut c_void;
        fn class_addMethod(
            cls: *mut c_void,
            name: *mut c_void,
            imp: unsafe extern "C" fn(),
            types: *const c_char,
        ) -> bool;
        fn class_getInstanceMethod(cls: *mut c_void, sel: *mut c_void) -> *mut c_void;
        fn method_setImplementation(method: *mut c_void, imp: unsafe extern "C" fn()) -> unsafe extern "C" fn();
        fn objc_msgSend();
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> *mut c_void;
        fn CGMainDisplayID() -> u32;
        fn CGDisplayBounds(display: u32) -> CGRect;
        fn CGDisplayIsAsleep(display: u32) -> u32;
        fn CGGetActiveDisplayList(max_displays: u32, active_displays: *mut u32, display_count: *mut u32) -> i32;
        fn CGRectMakeWithDictionaryRepresentation(dict: *mut c_void, rect: *mut CGRect) -> u8;
        static kCGWindowNumber: *const c_void;
        static kCGWindowBounds: *const c_void;
        static kCGWindowAlpha: *const c_void;
        static kCGWindowLayer: *const c_void;
    }

    // CGDisplayCreateUUIDFromDisplayID 声明在 ColorSync 框架里
    #[link(name = "ColorSync", kind = "framework")]
    extern "C" {
        fn CGDisplayCreateUUIDFromDisplayID(display: u32) -> *mut c_void;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFArrayGetCount(array: *mut c_void) -> isize;
        fn CFArrayGetValueAtIndex(array: *mut c_void, index: isize) -> *mut c_void;
        fn CFDictionaryGetValue(dict: *mut c_void, key: *const c_void) -> *mut c_void;
        fn CFNumberGetValue(number: *mut c_void, number_type: isize, value_ptr: *mut c_void) -> u8;
        fn CFUUIDCreateString(alloc: *mut c_void, uuid: *mut c_void) -> *mut c_void;
        fn CFStringGetCString(s: *mut c_void, buffer: *mut c_char, buffer_size: isize, encoding: u32) -> u8;
        fn CFRelease(cf: *mut c_void);
    }

    /// 根据显示器的逻辑边界（全局点坐标，主屏左上为原点）找到对应的 CGDirectDisplayID，
    /// 并返回 macOS 用来持久识别这块显示器的 UUID（跨重启/换分辨率保持稳定）。
    pub fn display_uuid_for_bounds(x: f64, y: f64, w: f64, h: f64) -> Option<String> {
        unsafe {
            let mut ids = [0u32; 16];
            let mut count: u32 = 0;
            if CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) != 0 || count == 0 {
                return None;
            }
            let mut best: Option<(f64, u32)> = None;
            for &id in ids.iter().take(count as usize) {
                let b = CGDisplayBounds(id);
                let score = (b.origin.x - x).abs()
                    + (b.origin.y - y).abs()
                    + (b.size.width - w).abs()
                    + (b.size.height - h).abs();
                if score <= 4.0 && best.map_or(true, |(s, _)| score < s) {
                    best = Some((score, id));
                }
            }
            let display_id = best?.1;
            let uuid = CGDisplayCreateUUIDFromDisplayID(display_id);
            if uuid.is_null() { return None; }
            let cf_str = CFUUIDCreateString(std::ptr::null_mut(), uuid);
            CFRelease(uuid);
            if cf_str.is_null() { return None; }
            let mut buf = [0 as c_char; 64];
            // kCFStringEncodingUTF8 = 0x08000100
            let ok = CFStringGetCString(cf_str, buf.as_mut_ptr(), buf.len() as isize, 0x0800_0100);
            CFRelease(cf_str);
            if ok == 0 { return None; }
            Some(std::ffi::CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned())
        }
    }

    /// 判断该窗口在给定屏幕坐标点（CoreGraphics 全局坐标，主屏左上角为原点、y 向下）
    /// 是否就是视觉上最上层的窗口。窗口被其他应用窗口遮挡时返回 false，
    /// 避免"鼠标在浏览器上、但坐标落在小组件窗口范围内"时误判为悬停。
    unsafe fn is_window_topmost_at_point(ns_window: *mut c_void, point: CGPoint) -> bool {
        let num_sel = sel_registerName(b"windowNumber\0".as_ptr() as _);
        let f_num: unsafe extern "C" fn(*mut c_void, *mut c_void) -> isize =
            std::mem::transmute(objc_msgSend as *const ());
        let our_num = f_num(ns_window, num_sel) as i64;

        // kCGWindowListOptionOnScreenOnly = 1：返回当前屏幕上所有可见窗口，按前到后排序
        let list = CGWindowListCopyWindowInfo(1, 0);
        if list.is_null() {
            // 查询失败时不阻断悬停判定（保持旧行为）
            return true;
        }

        let mut topmost_is_ours = false;
        let count = CFArrayGetCount(list);
        for i in 0..count {
            let dict = CFArrayGetValueAtIndex(list, i);
            if dict.is_null() { continue; }

            // 完全透明的窗口不参与遮挡判断
            let alpha_ptr = CFDictionaryGetValue(dict, kCGWindowAlpha);
            if !alpha_ptr.is_null() {
                let mut alpha: f64 = 1.0;
                if CFNumberGetValue(alpha_ptr, 6 /* kCFNumberFloat64Type */, &mut alpha as *mut f64 as *mut c_void) != 0
                    && alpha <= 0.001
                {
                    continue;
                }
            }

            // 跳过系统 UI 浮层（程序坞 layer=20 是一个覆盖全屏的透明窗口，菜单栏 24 等），
            // 它们恒在列表前部且大部分区域是透明的，不能作为"被遮挡"的依据
            let layer_ptr = CFDictionaryGetValue(dict, kCGWindowLayer);
            if !layer_ptr.is_null() {
                let mut layer: i64 = 0;
                if CFNumberGetValue(layer_ptr, 4 /* kCFNumberSInt64Type */, &mut layer as *mut i64 as *mut c_void) != 0
                    && layer >= 20
                {
                    continue;
                }
            }

            let bounds_ptr = CFDictionaryGetValue(dict, kCGWindowBounds);
            if bounds_ptr.is_null() { continue; }
            let mut rect = CGRect {
                origin: CGPoint { x: 0.0, y: 0.0 },
                size: CGSize { width: 0.0, height: 0.0 },
            };
            if CGRectMakeWithDictionaryRepresentation(bounds_ptr, &mut rect) == 0 { continue; }

            let inside = point.x >= rect.origin.x
                && point.x <= rect.origin.x + rect.size.width
                && point.y >= rect.origin.y
                && point.y <= rect.origin.y + rect.size.height;
            if !inside { continue; }

            // 前到后排序中第一个包含该点的窗口即视觉最上层
            let mut win_num: i64 = -1;
            let num_ptr = CFDictionaryGetValue(dict, kCGWindowNumber);
            if !num_ptr.is_null() {
                CFNumberGetValue(num_ptr, 4 /* kCFNumberSInt64Type */, &mut win_num as *mut i64 as *mut c_void);
            }
            topmost_is_ours = win_num == our_num;
            break;
        }

        CFRelease(list);
        topmost_is_ours
    }

    extern "C" {
        static _dispatch_main_q: c_void;
        fn dispatch_async_f(
            queue: *const c_void,
            context: *mut c_void,
            work: unsafe extern "C" fn(*mut c_void),
        );
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct CGPoint { x: f64, y: f64 }
    #[repr(C)]
    #[derive(Copy, Clone)]
    struct CGSize  { width: f64, height: f64 }
    #[repr(C)]
    #[derive(Copy, Clone)]
    struct CGRect  { origin: CGPoint, size: CGSize }

    /// Our constrainFrameRect override: removes x constraint, keeps y clamped to screen.
    unsafe extern "C" fn custom_constrain(
        _self: *mut c_void,
        _cmd:  *mut c_void,
        mut r: CGRect,
        screen: *mut c_void,
    ) -> CGRect {
        let w = _self as usize;
        if !MANAGED_WINS.iter().any(|a| a.load(Ordering::Relaxed) == w) {
            return r;
        }
        if !screen.is_null() {
            let frame_sel = sel_registerName(b"frame\0".as_ptr() as _);
            let msg: unsafe extern "C" fn(*mut c_void, *mut c_void) -> CGRect =
                std::mem::transmute(objc_msgSend as *const ());
            let sf = msg(screen, frame_sel);
            // Clamp y so window doesn't go above top of screen or below bottom.
            let max_y = sf.origin.y + sf.size.height;
            if r.origin.y + r.size.height > max_y {
                r.origin.y = max_y - r.size.height;
            }
            if r.origin.y < sf.origin.y {
                r.origin.y = sf.origin.y;
            }
            // x is intentionally NOT constrained.
        }
        r
    }

    unsafe fn msg_isize(obj: *mut c_void, sel: *mut c_void, val: isize) {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, isize) =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, sel, val);
    }
    unsafe fn msg_usize(obj: *mut c_void, sel: *mut c_void, val: usize) {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, sel, val);
    }

    struct FloatCtx { ns_window: *mut c_void, enable: bool }
    unsafe impl Send for FloatCtx {}

    unsafe extern "C" fn yes_imp(_this: *mut c_void, _cmd: *mut c_void) -> bool {
        true
    }

    // 小组件窗口永不成为 Key/Main Window：系统在窗口获得/失去焦点时会改变
    // NSGlassEffectView 的高光渲染（并带过渡动画），导致点击瞬间反光闪跳。
    // 交互依赖 acceptsFirstMouse，不依赖 key 状态。
    unsafe extern "C" fn no_imp(_this: *mut c_void, _cmd: *mut c_void) -> bool {
        false
    }

    // AppKit 在 App 激活时会绕过 canBecomeKeyWindow 把被点击的窗口设为 key；
    // 这里直接拦截私有的 _setIsKeyWindow:，保证小组件窗口的 key 状态恒为 false，
    // 从而完全屏蔽系统焦点态的玻璃高光重建（反光闪跳）。
    unsafe extern "C" fn noop_set_is_key(_this: *mut c_void, _cmd: *mut c_void, _state: i8) {}

    unsafe extern "C" fn yes_first_mouse_imp(_this: *mut c_void, _cmd: *mut c_void, _event: *mut c_void) -> bool {
        true
    }

    unsafe fn setup_accepts_first_mouse(win: *mut c_void, cls: *mut c_void) {
        let first_mouse_sel = sel_registerName(b"acceptsFirstMouse:\0".as_ptr() as _);
        let bool_event_types = b"c@:@\0".as_ptr() as *const c_char;
        let yes_fn: unsafe extern "C" fn() = std::mem::transmute(yes_first_mouse_imp as *const ());

        if !cls.is_null() {
            if !class_addMethod(cls, first_mouse_sel, yes_fn, bool_event_types) {
                let m = class_getInstanceMethod(cls, first_mouse_sel);
                if !m.is_null() { method_setImplementation(m, yes_fn); }
            }
        }

        if !win.is_null() {
            let cv_sel = sel_registerName(b"contentView\0".as_ptr() as _);
            let f_cv: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
                std::mem::transmute(objc_msgSend as *const ());
            let cv = f_cv(win, cv_sel);
            if !cv.is_null() {
                let cv_cls = object_getClass(cv);
                if !class_addMethod(cv_cls, first_mouse_sel, yes_fn, bool_event_types) {
                    let m = class_getInstanceMethod(cv_cls, first_mouse_sel);
                    if !m.is_null() { method_setImplementation(m, yes_fn); }
                }
            }
        }

        let wk_content_cls = objc_getClass(b"WKContentView\0".as_ptr() as _);
        if !wk_content_cls.is_null() {
            if !class_addMethod(wk_content_cls, first_mouse_sel, yes_fn, bool_event_types) {
                let m = class_getInstanceMethod(wk_content_cls, first_mouse_sel);
                if !m.is_null() { method_setImplementation(m, yes_fn); }
            }
        }

        let wk_web_cls = objc_getClass(b"WKWebView\0".as_ptr() as _);
        if !wk_web_cls.is_null() {
            if !class_addMethod(wk_web_cls, first_mouse_sel, yes_fn, bool_event_types) {
                let m = class_getInstanceMethod(wk_web_cls, first_mouse_sel);
                if !m.is_null() { method_setImplementation(m, yes_fn); }
            }
        }
    }

    unsafe extern "C" fn do_set_floating(ctx: *mut c_void) {
        let boxed = Box::from_raw(ctx as *mut FloatCtx);
        let win = boxed.ns_window;
        if win.is_null() { return; }

        let level_sel    = sel_registerName(b"setLevel:\0".as_ptr() as _);
        let behavior_sel = sel_registerName(b"setCollectionBehavior:\0".as_ptr() as _);
        let constrain_sel = sel_registerName(b"constrainFrameRect:toScreen:\0".as_ptr() as _);
        let types = b"{CGRect={CGPoint=dd}{CGSize=dd}}@:{CGRect={CGPoint=dd}{CGSize=dd}}@\0"
            .as_ptr() as *const c_char;
        let imp_fn: unsafe extern "C" fn() = std::mem::transmute(custom_constrain as *const ());

        if boxed.enable {
            register_managed_win(win);

            // Add constrainFrameRect to the window's existing class (tao's per-window subclass).
            // class_addMethod only succeeds if the method is NOT already in this exact class
            // (it's OK if it's in a superclass — that's what we want to override).
            let cls = object_getClass(win);
            let added = class_addMethod(cls, constrain_sel, imp_fn, types);
            if !added {
                // Method was already added on a previous toggle — replace its implementation.
                let m = class_getInstanceMethod(cls, constrain_sel);
                if !m.is_null() {
                    method_setImplementation(m, imp_fn);
                }
            }

            // 小组件窗口永不成为 Key/Main Window（避免焦点态玻璃高光闪跳）
            let key_sel = sel_registerName(b"canBecomeKeyWindow\0".as_ptr() as _);
            let main_sel = sel_registerName(b"canBecomeMainWindow\0".as_ptr() as _);
            let bool_types = b"c@:\0".as_ptr() as *const c_char;
            let no_fn: unsafe extern "C" fn() = std::mem::transmute(no_imp as *const ());
            if !class_addMethod(cls, key_sel, no_fn, bool_types) {
                let m = class_getInstanceMethod(cls, key_sel);
                if !m.is_null() { method_setImplementation(m, no_fn); }
            }
            if !class_addMethod(cls, main_sel, no_fn, bool_types) {
                let m = class_getInstanceMethod(cls, main_sel);
                if !m.is_null() { method_setImplementation(m, no_fn); }
            }
            // 小组件窗口不参与 App 激活：点击时不激活本 App，也就不产生 key 窗口，
            // 从根上避免系统在焦点切换时重建玻璃高光（反光闪跳/两个组件互相联动）。
            let nonact_sel = sel_registerName(b"_setNonactivatingPanel:\0".as_ptr() as _);
            msg_usize(win, nonact_sel, 1);
            let prev_sel = sel_registerName(b"_setPreventsActivation:\0".as_ptr() as _);
            msg_usize(win, prev_sel, 1);

            let setkey_sel = sel_registerName(b"_setIsKeyWindow:\0".as_ptr() as _);
            let void_types = b"v@:c\0".as_ptr() as *const c_char;
            let noop_fn: unsafe extern "C" fn() = std::mem::transmute(noop_set_is_key as *const ());
            if !class_addMethod(cls, setkey_sel, noop_fn, void_types) {
                let m = class_getInstanceMethod(cls, setkey_sel);
                if !m.is_null() { method_setImplementation(m, noop_fn); }
            }

            // 允许接收初次鼠标点击，空白处点击也能直接响应并激活
            setup_accepts_first_mouse(win, cls);

            let shadow_sel = sel_registerName(b"setHasShadow:\0".as_ptr() as _);
            msg_usize(win, shadow_sel, 0); // hasShadow: NO

            let opaque_sel = sel_registerName(b"setOpaque:\0".as_ptr() as _);
            msg_usize(win, opaque_sel, 0); // isOpaque: NO

            let nscolor_cls = objc_getClass(b"NSColor\0".as_ptr() as _);
            if !nscolor_cls.is_null() {
                let clear_sel = sel_registerName(b"clearColor\0".as_ptr() as _);
                let f_clear: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
                    std::mem::transmute(objc_msgSend as *const ());
                let clear_color = f_clear(nscolor_cls, clear_sel);
                if !clear_color.is_null() {
                    let bg_sel = sel_registerName(b"setBackgroundColor:\0".as_ptr() as _);
                    let f_bg: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
                        std::mem::transmute(objc_msgSend as *const ());
                    f_bg(win, bg_sel, clear_color);
                }
            }

            // NSFloatingWindowLevel = 3 (float above all apps)
            msg_isize(win, level_sel, 3);
            // NSWindowCollectionBehaviorCanJoinAllApplications (262144) = Stage Manager ignores management
            // NSWindowCollectionBehaviorStationary (16)                 = don't move when spaces change
            // NSWindowCollectionBehaviorCanJoinAllSpaces (1)
            // NSWindowCollectionBehaviorFullScreenAuxiliary (256)
            // NSWindowCollectionBehaviorIgnoresCycle (64)
            msg_usize(win, behavior_sel, 262144 | 256 | 64 | 16 | 1);

            let button_sel = sel_registerName(b"standardWindowButton:\0".as_ptr() as _);
            let hidden_sel = sel_registerName(b"setHidden:\0".as_ptr() as _);
            let f_btn: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void =
                std::mem::transmute(objc_msgSend as *const ());
            let f_hide: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) =
                std::mem::transmute(objc_msgSend as *const ());
            for btn_type in 0..=2 {
                let btn = f_btn(win, button_sel, btn_type);
                if !btn.is_null() {
                    f_hide(btn, hidden_sel, 1);
                }
            }

            let inval_sel = sel_registerName(b"invalidateShadow\0".as_ptr() as _);
            let f_inval: unsafe extern "C" fn(*mut c_void, *mut c_void) =
                std::mem::transmute(objc_msgSend as *const ());
            f_inval(win, inval_sel);

            let order_front_sel = sel_registerName(b"orderFront:\0".as_ptr() as _);
            let f_order: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
                std::mem::transmute(objc_msgSend as *const ());
            f_order(win, order_front_sel, std::ptr::null_mut());
        } else {
            unregister_managed_win(win);
            msg_isize(win, level_sel, 0);
            msg_usize(win, behavior_sel, 0);
        }
    }

    pub fn schedule_set_floating(ns_window: *mut c_void, enable: bool) {
        if ns_window.is_null() { return; }
        let ctx = Box::into_raw(Box::new(FloatCtx { ns_window, enable }));
        unsafe {
            dispatch_async_f(&_dispatch_main_q, ctx as *mut c_void, do_set_floating);
        }
    }

    struct DesktopPinCtx { ns_window: *mut c_void, enable: bool }
    unsafe impl Send for DesktopPinCtx {}

    unsafe extern "C" fn do_set_desktop_pin(ctx: *mut c_void) {
        let boxed = Box::from_raw(ctx as *mut DesktopPinCtx);
        let win = boxed.ns_window;
        if win.is_null() { return; }

        let level_sel    = sel_registerName(b"setLevel:\0".as_ptr() as _);
        let behavior_sel = sel_registerName(b"setCollectionBehavior:\0".as_ptr() as _);
        let constrain_sel = sel_registerName(b"constrainFrameRect:toScreen:\0".as_ptr() as _);
        let types = b"{CGRect={CGPoint=dd}{CGSize=dd}}@:{CGRect={CGPoint=dd}{CGSize=dd}}@\0"
            .as_ptr() as *const c_char;
        let imp_fn: unsafe extern "C" fn() = std::mem::transmute(custom_constrain as *const ());

        if boxed.enable {
            register_managed_win(win);
            let cls = object_getClass(win);
            let added = class_addMethod(cls, constrain_sel, imp_fn, types);
            if !added {
                let m = class_getInstanceMethod(cls, constrain_sel);
                if !m.is_null() {
                    method_setImplementation(m, imp_fn);
                }
            }

            // 小组件窗口永不成为 Key/Main Window（避免焦点态玻璃高光闪跳）
            let key_sel = sel_registerName(b"canBecomeKeyWindow\0".as_ptr() as _);
            let main_sel = sel_registerName(b"canBecomeMainWindow\0".as_ptr() as _);
            let bool_types = b"c@:\0".as_ptr() as *const c_char;
            let no_fn: unsafe extern "C" fn() = std::mem::transmute(no_imp as *const ());
            if !class_addMethod(cls, key_sel, no_fn, bool_types) {
                let m = class_getInstanceMethod(cls, key_sel);
                if !m.is_null() { method_setImplementation(m, no_fn); }
            }
            if !class_addMethod(cls, main_sel, no_fn, bool_types) {
                let m = class_getInstanceMethod(cls, main_sel);
                if !m.is_null() { method_setImplementation(m, no_fn); }
            }
            // 小组件窗口不参与 App 激活：点击时不激活本 App，也就不产生 key 窗口，
            // 从根上避免系统在焦点切换时重建玻璃高光（反光闪跳/两个组件互相联动）。
            let nonact_sel = sel_registerName(b"_setNonactivatingPanel:\0".as_ptr() as _);
            msg_usize(win, nonact_sel, 1);
            let prev_sel = sel_registerName(b"_setPreventsActivation:\0".as_ptr() as _);
            msg_usize(win, prev_sel, 1);

            let setkey_sel = sel_registerName(b"_setIsKeyWindow:\0".as_ptr() as _);
            let void_types = b"v@:c\0".as_ptr() as *const c_char;
            let noop_fn: unsafe extern "C" fn() = std::mem::transmute(noop_set_is_key as *const ());
            if !class_addMethod(cls, setkey_sel, noop_fn, void_types) {
                let m = class_getInstanceMethod(cls, setkey_sel);
                if !m.is_null() { method_setImplementation(m, noop_fn); }
            }

            // 允许接收初次鼠标点击，空白处点击也能直接响应并激活
            setup_accepts_first_mouse(win, cls);

            // 消除 macOS 窗口四角黑色直角系统阴影与背景
            let shadow_sel = sel_registerName(b"setHasShadow:\0".as_ptr() as _);
            msg_usize(win, shadow_sel, 0); // hasShadow: NO

            let opaque_sel = sel_registerName(b"setOpaque:\0".as_ptr() as _);
            msg_usize(win, opaque_sel, 0); // isOpaque: NO

            let nscolor_cls = objc_getClass(b"NSColor\0".as_ptr() as _);
            if !nscolor_cls.is_null() {
                let clear_sel = sel_registerName(b"clearColor\0".as_ptr() as _);
                let f_clear: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
                    std::mem::transmute(objc_msgSend as *const ());
                let clear_color = f_clear(nscolor_cls, clear_sel);
                if !clear_color.is_null() {
                    let bg_sel = sel_registerName(b"setBackgroundColor:\0".as_ptr() as _);
                    let f_bg: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
                        std::mem::transmute(objc_msgSend as *const ());
                    f_bg(win, bg_sel, clear_color);
                }
            }

            // 桌面小组件窗口层级设置为 -1 (即 kCGNormalWindowLevel - 1)：
            // 1. 普通应用窗口和 macOS 台前调度 (Stage Manager) 的缩略图堆叠卡片都在 Level 0 或更高。
            //    小组件处于 Level -1，意味着台前调度的卡片和所有普通窗口永远天然位于小组件上方，
            //    绝不会被小组件遮挡！
            // 2. Finder (访达) 的桌面全屏壁纸处于 kCGDesktopWindowLevel (-2147483623)，
            //    Level -1 远高于壁纸层，因此鼠标点击、拖拽操作绝不会被桌面背景拦截，
            //    小组件内的所有按钮和卡片均能流畅点击交互！
            msg_isize(win, level_sel, -1);

            // 1: canJoinAllSpaces (所有桌面空间可见)
            // 16: stationary (切换桌面空间时不移动)
            // 64: ignoresCycle (Cmd+Tab 轮巡不选中)
            // 256: fullScreenAuxiliary (全屏时作为辅助窗口)
            // 262144: canJoinAllApplications (Stage Manager 识别为桌面组件，不作为独立舞台应用管理或遮挡卡片)
            msg_usize(win, behavior_sel, 1 | 16 | 64 | 256 | 262144);

            // 隐藏红黄绿按钮（macOS 交通灯按钮），保持 FullSizeContentView 完整不被破坏
            let button_sel = sel_registerName(b"standardWindowButton:\0".as_ptr() as _);
            let hidden_sel = sel_registerName(b"setHidden:\0".as_ptr() as _);
            let f_btn: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void =
                std::mem::transmute(objc_msgSend as *const ());
            let f_hide: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) =
                std::mem::transmute(objc_msgSend as *const ());
            for btn_type in 0..=2 {
                let btn = f_btn(win, button_sel, btn_type);
                if !btn.is_null() {
                    f_hide(btn, hidden_sel, 1); // hidden = YES
                }
            }

            let inval_sel = sel_registerName(b"invalidateShadow\0".as_ptr() as _);
            let f_inval: unsafe extern "C" fn(*mut c_void, *mut c_void) =
                std::mem::transmute(objc_msgSend as *const ());
            f_inval(win, inval_sel);

            // orderBack: 沉在底层壁纸上
            let order_back_sel = sel_registerName(b"orderBack:\0".as_ptr() as _);
            let f_order: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
                std::mem::transmute(objc_msgSend as *const ());
            f_order(win, order_back_sel, std::ptr::null_mut());
        } else {
            unregister_managed_win(win);

            // 恢复红黄绿按钮显示（始终保持在窗口内部左上角，绝不脱离或漂出窗口）
            let button_sel = sel_registerName(b"standardWindowButton:\0".as_ptr() as _);
            let hidden_sel = sel_registerName(b"setHidden:\0".as_ptr() as _);
            let f_btn: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void =
                std::mem::transmute(objc_msgSend as *const ());
            let f_hide: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) =
                std::mem::transmute(objc_msgSend as *const ());
            for btn_type in 0..=2 {
                let btn = f_btn(win, button_sel, btn_type);
                if !btn.is_null() {
                    f_hide(btn, hidden_sel, 0); // hidden = NO
                }
            }

            // 恢复系统窗口正常阴影
            let shadow_sel = sel_registerName(b"setHasShadow:\0".as_ptr() as _);
            msg_usize(win, shadow_sel, 1); // hasShadow: YES

            let inval_sel = sel_registerName(b"invalidateShadow\0".as_ptr() as _);
            let f_inval: unsafe extern "C" fn(*mut c_void, *mut c_void) =
                std::mem::transmute(objc_msgSend as *const ());
            f_inval(win, inval_sel);

            // Normal Window Level = 0
            msg_isize(win, level_sel, 0);
            msg_usize(win, behavior_sel, 0);

            // orderFront:
            let order_front_sel = sel_registerName(b"orderFront:\0".as_ptr() as _);
            let f_order: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
                std::mem::transmute(objc_msgSend as *const ());
            f_order(win, order_front_sel, std::ptr::null_mut());
        }
    }


    unsafe extern "C" fn do_elevate_to_front(ctx: *mut c_void) {
        let win = ctx;
        if win.is_null() { return; }

        let level_sel = sel_registerName(b"setLevel:\0".as_ptr() as _);
        // 临时提升层级到 3 (NSFloatingWindowLevel)，确保立即越过任何遮挡的常规应用窗口
        msg_isize(win, level_sel, 3);

        let order_front_sel = sel_registerName(b"orderFrontRegardless\0".as_ptr() as _);
        let f_front: unsafe extern "C" fn(*mut c_void, *mut c_void) =
            std::mem::transmute(objc_msgSend as *const ());
        f_front(win, order_front_sel);

    }

    /// 当小组件被点击获得焦点时，临时提升到最前台让用户交互
    pub fn schedule_elevate_to_front(ns_window: *mut c_void) {
        if ns_window.is_null() { return; }
        unsafe {
            let ns_thread_cls = objc_getClass(b"NSThread\0".as_ptr() as _);
            let is_main_sel = sel_registerName(b"isMainThread\0".as_ptr() as _);
            let f_is_main: unsafe extern "C" fn(*mut c_void, *mut c_void) -> bool =
                std::mem::transmute(objc_msgSend as *const ());
            if !ns_thread_cls.is_null() && f_is_main(ns_thread_cls, is_main_sel) {
                do_elevate_to_front(ns_window);
            } else {
                dispatch_async_f(&_dispatch_main_q, ns_window, do_elevate_to_front);
            }
        }
    }

    unsafe extern "C" fn do_sink_to_desktop(ctx: *mut c_void) {
        let win = ctx;
        if win.is_null() { return; }

        let level_sel = sel_registerName(b"setLevel:\0".as_ptr() as _);
        // 恢复沉降到桌面 -1 层级 (处于所有应用与台前调度下方)
        msg_isize(win, level_sel, -1);

        let order_back_sel = sel_registerName(b"orderBack:\0".as_ptr() as _);
        let f_order: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
            std::mem::transmute(objc_msgSend as *const ());
        f_order(win, order_back_sel, std::ptr::null_mut());
    }

    /// 当小组件失去焦点时，恢复沉降回桌面底层
    pub fn schedule_sink_to_desktop(ns_window: *mut c_void) {
        if ns_window.is_null() { return; }
        unsafe {
            dispatch_async_f(&_dispatch_main_q, ns_window, do_sink_to_desktop);
        }
    }

    pub fn schedule_set_desktop_pin(ns_window: *mut c_void, enable: bool) {
        if ns_window.is_null() { return; }
        let ctx = Box::into_raw(Box::new(DesktopPinCtx { ns_window, enable }));
        unsafe {
            dispatch_async_f(&_dispatch_main_q, ctx as *mut c_void, do_set_desktop_pin);
        }
    }

    #[repr(C)]
    #[derive(Copy, Clone, Debug)]
    pub struct NSPoint {
        pub x: f64,
        pub y: f64,
    }

    fn occlusion_cache() -> &'static std::sync::Mutex<std::collections::HashMap<usize, (std::time::Instant, bool)>> {
        static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<usize, (std::time::Instant, bool)>>> =
            std::sync::OnceLock::new();
        CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
    }

    /// 显示屏是否处于睡眠状态（锁屏/休眠时暂停轮询，避免无意义唤醒）
    pub fn display_is_asleep() -> bool {
        unsafe { CGDisplayIsAsleep(CGMainDisplayID()) != 0 }
    }

    /// 获取鼠标相对于该 NSWindow 的客户区坐标（左上角为 0,0）。
    /// 无论窗口是否为 Key/Active Window，该方法都能瞬时返回鼠标相对坐标。
    pub fn get_window_client_mouse_location(ns_window: *mut c_void) -> Option<(f64, f64)> {
        if ns_window.is_null() { return None; }
        unsafe {
            let mouse_sel = sel_registerName(b"mouseLocationOutsideOfEventStream\0".as_ptr() as _);
            let frame_sel = sel_registerName(b"frame\0".as_ptr() as _);
            let f_mouse: unsafe extern "C" fn(*mut c_void, *mut c_void) -> NSPoint =
                std::mem::transmute(objc_msgSend as *const ());
            let f_frame: unsafe extern "C" fn(*mut c_void, *mut c_void) -> CGRect =
                std::mem::transmute(objc_msgSend as *const ());

            let pt = f_mouse(ns_window, mouse_sel);
            let frame = f_frame(ns_window, frame_sel);

            let width = frame.size.width;
            let height = frame.size.height;

            let client_x = pt.x;
            let client_y = height - pt.y;

            if client_x >= 0.0 && client_x <= width && client_y >= 0.0 && client_y <= height {
                // 遮挡检测：鼠标坐标落在窗口范围内，但窗口被其他应用窗口完全盖住时，
                // 不应视为悬停（例如小组件放在浏览器下方，鼠标停在浏览器上）。
                let cocoa_x = frame.origin.x + pt.x;
                let cocoa_y = frame.origin.y + pt.y;
                // NSScreen 坐标（左下原点、y 向上）→ CoreGraphics 坐标（主屏左上原点、y 向下）
                let main_height = CGDisplayBounds(CGMainDisplayID()).size.height;
                let cg_point = CGPoint { x: cocoa_x, y: main_height - cocoa_y };
                let key = ns_window as usize;
                let now = std::time::Instant::now();
                let cached = occlusion_cache()
                    .lock()
                    .ok()
                    .and_then(|m| m.get(&key).copied());
                let topmost = match cached {
                    Some((t, v)) if now.duration_since(t) < std::time::Duration::from_millis(200) => v,
                    _ => {
                        let v = is_window_topmost_at_point(ns_window, cg_point);
                        if let Ok(mut m) = occlusion_cache().lock() {
                            m.insert(key, (now, v));
                        }
                        v
                    }
                };
                if !topmost {
                    return None;
                }
                Some((client_x, client_y))
            } else {
                None
            }
        }
    }

    unsafe extern "C" fn do_enable_mouse_tracking(ctx: *mut c_void) {
        let win = ctx;
        if win.is_null() { return; }
        let accepts_sel = sel_registerName(b"setAcceptsMouseMovedEvents:\0".as_ptr() as _);
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) =
            std::mem::transmute(objc_msgSend as *const ());
        f(win, accepts_sel, 1);
    }

    pub fn schedule_enable_mouse_tracking(ns_window: *mut c_void) {
        if ns_window.is_null() { return; }
        unsafe {
            dispatch_async_f(&_dispatch_main_q, ns_window, do_enable_mouse_tracking);
        }
    }
}

#[cfg(not(target_os = "macos"))]
#[allow(dead_code)]
mod macos_window {
    use std::ffi::c_void;
    pub fn get_window_client_mouse_location(_ns_window: *mut c_void) -> Option<(f64, f64)> {
        None
    }
    pub fn schedule_enable_mouse_tracking(_ns_window: *mut c_void) {}
}

#[cfg(target_os = "windows")]
mod windows_window {
    #[repr(C)]
    #[derive(Copy, Clone, Debug)]
    pub struct POINT {
        pub x: i32,
        pub y: i32,
    }

    #[repr(C)]
    #[derive(Copy, Clone, Debug)]
    pub struct RECT {
        pub left: i32,
        pub top: i32,
        pub right: i32,
        pub bottom: i32,
    }

    #[link(name = "dwmapi")]
    #[link(name = "gdi32")]
    #[link(name = "user32")]
    #[allow(dead_code)]
    extern "system" {
        fn GetWindowLongPtrW(hWnd: isize, nIndex: i32) -> isize;
        fn SetWindowLongPtrW(hWnd: isize, nIndex: i32, dwNewLong: isize) -> isize;
        fn GetCursorPos(lpPoint: *mut POINT) -> i32;
        fn ScreenToClient(hWnd: isize, lpPoint: *mut POINT) -> i32;
        fn GetClientRect(hWnd: isize, lpRect: *mut RECT) -> i32;
        fn IsWindow(hWnd: isize) -> i32;
        fn SetWindowPos(
            hWnd: isize,
            hWndInsertAfter: isize,
            X: i32,
            Y: i32,
            cx: i32,
            cy: i32,
            uFlags: u32,
        ) -> i32;
        fn SetWindowRgn(hWnd: isize, hRgn: isize, bRedraw: i32) -> i32;
        fn DwmSetWindowAttribute(
            hwnd: isize,
            dwAttribute: u32,
            pvAttribute: *const std::ffi::c_void,
            cbAttribute: u32,
        ) -> i32;
    }

    /// 获取鼠标相对于该 HWND 的客户区坐标（左上角为 0,0）。
    /// 无论窗口是否为激活窗口，该方法都能瞬时返回鼠标相对逻辑坐标。
    pub fn get_window_client_mouse_location(hwnd: isize, scale_factor: f64) -> Option<(f64, f64)> {
        if hwnd == 0 {
            return None;
        }
        unsafe {
            if IsWindow(hwnd) == 0 {
                return None;
            }
            let mut pt = POINT { x: 0, y: 0 };
            if GetCursorPos(&mut pt) == 0 {
                return None;
            }
            if ScreenToClient(hwnd, &mut pt) == 0 {
                return None;
            }
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetClientRect(hwnd, &mut rect) == 0 {
                return None;
            }

            if pt.x >= rect.left && pt.x <= rect.right && pt.y >= rect.top && pt.y <= rect.bottom {
                let factor = if scale_factor > 0.0 { scale_factor } else { 1.0 };
                let client_x = (pt.x as f64) / factor;
                let client_y = (pt.y as f64) / factor;
                Some((client_x, client_y))
            } else {
                None
            }
        }
    }

    /// 为 Windows 小组件模式配置纯净无边框窗口环境（清除任何系统区域剪裁，移除边框高光与系统圆角）
    pub fn configure_widget_window(hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        unsafe {
            if IsWindow(hwnd) == 0 {
                return;
            }

            // 彻底清除物理裁切区域，避免 Win32 判定为复合异形窗口导致非客户区标题栏/按钮泄漏
            SetWindowRgn(hwnd, 0, 1);

            // 1. 禁用 Windows 11 DWM 系统边框高光
            let border_color: u32 = 0xFFFFFFFE; // DWMWA_COLOR_NONE
            let _ = DwmSetWindowAttribute(hwnd, 34 /* DWMWA_BORDER_COLOR */, &border_color as *const _ as _, 4);

            // 2. 禁用 Windows 11 DWM 默认圆角，由 Webview clip-path 统一精确掌控 16px 圆角
            let corner_pref: u32 = 1; // DWMWCP_DONOTROUND
            let _ = DwmSetWindowAttribute(hwnd, 33 /* DWMWA_WINDOW_CORNER_PREFERENCE */, &corner_pref as *const _ as _, 4);

            // 3. 禁用 DWM 默认背景材质 (DWMSBT_NONE)，保持纯透明 WebView2 通道
            let backdrop_type: u32 = 1; // DWMSBT_NONE
            let _ = DwmSetWindowAttribute(hwnd, 38 /* DWMWA_SYSTEMBACKDROP_TYPE */, &backdrop_type as *const _ as _, 4);
        }
    }

    /// 在 Windows 下设置小组件桌面层级 (常驻底层壁纸 vs 悬浮最顶层)
    pub fn set_desktop_pin(hwnd: isize, pin: bool) {
        if hwnd == 0 {
            return;
        }
        const HWND_TOPMOST: isize = -1;
        const HWND_BOTTOM: isize = 1;
        const HWND_NOTOPMOST: isize = -2;
        const SWP_NOSIZE: u32 = 0x0001;
        const SWP_NOMOVE: u32 = 0x0002;
        const SWP_NOACTIVATE: u32 = 0x0010;
        const SWP_SHOWWINDOW: u32 = 0x0040;
        const GWL_EXSTYLE: i32 = -20;
        const WS_EX_TOPMOST: isize = 0x00000008;

        unsafe {
            if IsWindow(hwnd) == 0 {
                return;
            }
            if pin {
                // 底层常驻桌面模式：取消置顶样式，并沉入底层壁纸
                let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                if (ex_style & WS_EX_TOPMOST) != 0 {
                    SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex_style & !WS_EX_TOPMOST);
                }
                SetWindowPos(
                    hwnd,
                    HWND_NOTOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                SetWindowPos(
                    hwnd,
                    HWND_BOTTOM,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            } else {
                // 悬浮置顶模式：注入 WS_EX_TOPMOST 并提升到系统最顶层 (永远在所有应用上方)
                let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                if (ex_style & WS_EX_TOPMOST) == 0 {
                    SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex_style | WS_EX_TOPMOST);
                }
                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
        }
    }

    /// 当小组件被点击获得焦点时，临时提升层级到顶层让用户交互
    pub fn bring_to_front(hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        const HWND_TOP: isize = 0;
        const SWP_NOSIZE: u32 = 0x0001;
        const SWP_NOMOVE: u32 = 0x0002;
        const SWP_SHOWWINDOW: u32 = 0x0040;
        unsafe {
            if IsWindow(hwnd) == 0 {
                return;
            }
            SetWindowPos(
                hwnd,
                HWND_TOP,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
        }
    }
}


#[derive(Clone, Serialize, Deserialize, Debug)]
struct GotifyMessage {
    id: u64,
    appid: u64,
    message: String,
    title: String,
    priority: u32,
    date: String,
    extras: Option<HashMap<String, serde_json::Value>>,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
struct ConnectionConfig {
    server_url: String,
    client_token: String,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
struct SoundConfig {
    sound_enabled: bool,
    min_priority: u32,
}

impl Default for SoundConfig {
    fn default() -> Self {
        SoundConfig {
            sound_enabled: true,
            min_priority: 0,
        }
    }
}

fn load_sound_config_from_file() -> SoundConfig {
    let config_dir = get_config_dir();
    let config_path = format!("{}/.gotify_sound_config.json", config_dir);
    if let Ok(content) = std::fs::read_to_string(&config_path) {
        if let Ok(config) = serde_json::from_str::<SoundConfig>(&content) {
            return config;
        }
    }
    SoundConfig::default()
}

#[tauri::command]
fn get_sound_config() -> SoundConfig {
    load_sound_config_from_file()
}

#[tauri::command]
fn save_sound_config(sound_enabled: bool, min_priority: u32) -> Result<(), String> {
    let config = SoundConfig {
        sound_enabled,
        min_priority,
    };
    let config_dir = get_config_dir();
    let config_path = format!("{}/.gotify_sound_config.json", config_dir);
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap())
        .map_err(|e| format!("保存声音设置失败: {}", e))
}

// ─────────────────────────────────────────────────────────────────────────────
// 验证码自动复制
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Serialize, Deserialize, Debug)]
struct AutoCopyConfig {
    #[serde(default = "default_autocopy_enabled")]
    enabled: bool,
}

fn default_autocopy_enabled() -> bool {
    true
}

impl Default for AutoCopyConfig {
    fn default() -> Self {
        AutoCopyConfig { enabled: true }
    }
}

fn load_autocopy_config_from_file() -> AutoCopyConfig {
    let config_dir = get_config_dir();
    let config_path = format!("{}/.gotify_autocopy_config.json", config_dir);
    if let Ok(content) = std::fs::read_to_string(&config_path) {
        if let Ok(config) = serde_json::from_str::<AutoCopyConfig>(&content) {
            return config;
        }
    }
    AutoCopyConfig::default()
}

#[tauri::command]
fn get_autocopy_config() -> AutoCopyConfig {
    load_autocopy_config_from_file()
}

#[tauri::command]
fn save_autocopy_config(enabled: bool) -> Result<(), String> {
    let config = AutoCopyConfig { enabled };
    let config_dir = get_config_dir();
    let config_path = format!("{}/.gotify_autocopy_config.json", config_dir);
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap())
        .map_err(|e| format!("保存验证码自动复制设置失败: {}", e))
}

/// 验证码语境关键词（小写匹配）
const VERIFICATION_KEYWORDS: &[&str] = &[
    "验证码",
    "校验码",
    "动态码",
    "动态密码",
    "确认码",
    "安全码",
    "登录码",
    "认证码",
    "短信码",
    "激活码",
    "verification code",
    "verify code",
    "security code",
    "confirmation code",
    "login code",
    "sign-in code",
    "sign in code",
    "authentication code",
    "auth code",
    "one-time password",
    "one time password",
    "one-time code",
    "one time code",
    "2fa code",
    "two-factor code",
    "two factor code",
    "otp",
    "passcode",
];

/// 数字前面出现这些标签时，更可能是尾号/单号/金额而不是验证码
const NON_CODE_LABELS: &[&str] = &[
    "尾号", "卡号", "账号", "帐号", "手机号", "手机", "电话", "订单", "单号", "编号", "工号",
    "房号", "余额", "金额", "积分", "流量", "价格", "优惠", "座位", "序号", "批次", "版本",
    "区号", "分机", "邮编", "号码", "第", "满", "立减", "返现", "no.", "order", "account", "card",
    "phone", "amount",
];

/// 数字后面紧跟这些单位时，大多表示年份/金额/时长/数量而不是验证码
const NON_CODE_UNITS: &[&str] = &[
    "年", "月", "日", "元", "块", "角", "分", "秒", "分钟", "小时", "天", "周", "岁", "位",
    "个", "次", "条", "笔", "楼", "室", "层", "折", "减", "%", "％", "℃", "度", "克", "千克", "米",
    "公里", "km", "KM", "MB", "GB", "KB", "万", "亿", "千", "百", "股", "点", "倍", "件", "台",
    "张", "号",
];

#[derive(Clone, Debug, PartialEq, Eq)]
struct CodeCandidate {
    code: String,
    start: usize,
    end: usize,
}

fn normalize_fullwidth_digits(input: &str) -> String {
    input
        .chars()
        .map(|c| match c {
            '\u{FF10}'..='\u{FF19}' => {
                char::from_u32(c as u32 - 0xFF10 + b'0' as u32).unwrap_or(c)
            }
            '\u{3000}' => ' ',
            _ => c,
        })
        .collect()
}

fn find_verification_keywords(lower: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    for keyword in VERIFICATION_KEYWORDS {
        for (start, matched) in lower.match_indices(keyword) {
            let end = start + matched.len();
            // 英文关键词要求整词匹配，避免 "otp" 命中其它单词的一部分
            if keyword.is_ascii() {
                let before_alnum = lower[..start]
                    .chars()
                    .next_back()
                    .map(|c| c.is_ascii_alphanumeric())
                    .unwrap_or(false);
                let after_alnum = lower[end..]
                    .chars()
                    .next()
                    .map(|c| c.is_ascii_alphanumeric())
                    .unwrap_or(false);
                if before_alnum || after_alnum {
                    continue;
                }
            }
            spans.push((start, end));
        }
    }
    spans
}

/// 提取 4~8 位纯数字验证码；支持 "123 456" / "123-456" 这种分组写法（合并输出纯数字）
fn collect_digit_candidates(text: &str) -> Vec<CodeCandidate> {
    let bytes = text.as_bytes();
    let mut candidates = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let mut groups: Vec<(usize, usize)> = Vec::new();
        let mut pos = i;
        loop {
            let group_start = pos;
            while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                pos += 1;
            }
            let group_len = pos - group_start;
            groups.push((group_start, pos));
            // 单组超过 4 位就不再与后面的数字合并（例如 "123456 5分钟" 不能拼成 1234565）
            if group_len > 4 || groups.len() >= 3 {
                break;
            }
            let mut next = pos;
            if next < bytes.len() && matches!(bytes[next], b' ' | b'-' | b'\t') {
                next += 1;
                if next < bytes.len() && bytes[next].is_ascii_digit() {
                    pos = next;
                    continue;
                }
            }
            break;
        }
        let total: usize = groups.iter().map(|(s, e)| e - s).sum();
        if (4..=8).contains(&total) {
            let mut code = String::with_capacity(total);
            for &(s, e) in &groups {
                code.push_str(&text[s..e]);
            }
            candidates.push(CodeCandidate {
                code,
                start: groups[0].0,
                end: groups.last().map(|g| g.1).unwrap_or(pos),
            });
        }
        i = if pos > i { pos } else { i + 1 };
    }
    candidates
}

fn chars_before(text: &str, byte_idx: usize, count: usize) -> String {
    let mut chars: Vec<char> = text[..byte_idx].chars().rev().take(count).collect();
    chars.reverse();
    chars.into_iter().collect()
}

fn chars_after(text: &str, byte_idx: usize, count: usize) -> String {
    text[byte_idx..].chars().take(count).collect()
}

fn preceded_by_non_code_label(before: &str) -> bool {
    let mut s = before.trim_end();
    loop {
        let Some(c) = s.chars().last() else { break };
        if matches!(c, '为' | '是' | '：' | ':' | '#' | ' ' | '　') {
            s = &s[..s.len() - c.len_utf8()];
        } else {
            break;
        }
    }
    NON_CODE_LABELS.iter().any(|label| s.ends_with(label))
}

fn followed_by_non_code_unit(after: &str) -> bool {
    let trimmed = after.trim_start_matches([' ', '\t', '　']);
    NON_CODE_UNITS.iter().any(|unit| trimmed.starts_with(unit))
}

/// 从通知标题+正文中提取验证码；只有明确出现验证码关键词且附近存在 4~8 位数字时才返回。
/// 返回内容只包含验证码本身（去掉空格/连字符）。
fn extract_verification_code(title: &str, message: &str) -> Option<String> {
    let normalized = normalize_fullwidth_digits(&format!("{}\n{}", title, message));
    let lower = normalized.to_ascii_lowercase();
    let keyword_spans = find_verification_keywords(&lower);
    if keyword_spans.is_empty() {
        return None;
    }

    let mut best: Option<(i64, CodeCandidate)> = None;
    for cand in collect_digit_candidates(&normalized) {
        let before = chars_before(&normalized, cand.start, 12);
        let after = chars_after(&normalized, cand.end, 10);
        let before_lower = before.to_ascii_lowercase();

        if preceded_by_non_code_label(&before_lower) || followed_by_non_code_unit(&after) {
            continue;
        }
        // 数字紧贴英文字母时通常是更长编号的一部分（如 G123456），不截取子串
        if normalized[..cand.start]
            .chars()
            .next_back()
            .map(|c| c.is_ascii_alphabetic())
            .unwrap_or(false)
            || normalized[cand.end..]
                .chars()
                .next()
                .map(|c| c.is_ascii_alphabetic())
                .unwrap_or(false)
        {
            continue;
        }
        // 小数（如 1234.56）不是验证码
        if let Some(rest) = normalized[cand.end..].strip_prefix('.') {
            if rest.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) {
                continue;
            }
        }
        // 链接里的数字片段不当作验证码
        let token_start = normalized[..cand.start]
            .rfind(char::is_whitespace)
            .map(|idx| idx + 1)
            .unwrap_or(0);
        let token_end = normalized[cand.end..]
            .find(char::is_whitespace)
            .map(|idx| cand.end + idx)
            .unwrap_or(normalized.len());
        let token_lower = &lower[token_start..token_end];
        if token_lower.contains("http://") || token_lower.contains("https://") || token_lower.contains("www.") {
            continue;
        }

        let Some(distance) = keyword_spans
            .iter()
            .map(|&(ks, ke)| {
                if cand.end <= ks {
                    ks - cand.end
                } else if ke <= cand.start {
                    cand.start - ke
                } else {
                    0
                }
            })
            .min()
        else {
            continue;
        };
        // 离关键词太远的数字多半不是这条通知里的验证码
        if distance > 60 {
            continue;
        }
        let length_penalty = match cand.code.len() {
            6 => 0,
            4 | 8 => 3,
            _ => 6,
        };
        let score = distance as i64 * 10 + length_penalty;
        if best.as_ref().map(|(best_score, _)| score < *best_score).unwrap_or(true) {
            best = Some((score, cand));
        }
    }
    best.map(|(_, cand)| cand.code)
}

/// 把文本写入系统剪贴板（macOS 使用 NSPasteboard，Windows 使用系统剪贴板）
fn copy_text_to_clipboard(text: &str) -> Result<(), String> {
    let mut clipboard = arboard::Clipboard::new().map_err(|e| format!("无法访问剪贴板: {}", e))?;
    clipboard
        .set_text(text.to_string())
        .map_err(|e| format!("写入剪贴板失败: {}", e))
}

#[tauri::command]
fn get_unread_effect() -> String {
    let config_dir = get_config_dir();
    let config_path = format!("{}/.gotify_unread_effect.json", config_dir);
    if let Ok(content) = std::fs::read_to_string(&config_path) {
        if let Ok(effect) = serde_json::from_str::<String>(&content) {
            return effect;
        }
    }
    "aurora".to_string()
}

#[tauri::command]
fn save_unread_effect(app: tauri::AppHandle, effect: String) -> Result<(), String> {
    let config_dir = get_config_dir();
    let config_path = format!("{}/.gotify_unread_effect.json", config_dir);
    let _ = std::fs::write(&config_path, serde_json::to_string(&effect).unwrap());
    let _ = app.emit("tauri://unread-effect-changed", serde_json::json!({ "effect": effect }));
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnreadBounceConfig {
    pub enabled: bool,
    pub amplitude: u32,
}

impl Default for UnreadBounceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            amplitude: 6,
        }
    }
}

#[tauri::command]
fn get_unread_bounce() -> UnreadBounceConfig {
    let config_dir = get_config_dir();
    let config_path = format!("{}/.gotify_unread_bounce.json", config_dir);
    if let Ok(content) = std::fs::read_to_string(&config_path) {
        if let Ok(cfg) = serde_json::from_str::<UnreadBounceConfig>(&content) {
            return cfg;
        }
    }
    UnreadBounceConfig::default()
}

#[tauri::command]
fn save_unread_bounce(app: tauri::AppHandle, enabled: bool, amplitude: u32) -> Result<UnreadBounceConfig, String> {
    let clamped_amp = amplitude.clamp(2, 24);
    let cfg = UnreadBounceConfig { enabled, amplitude: clamped_amp };
    let config_dir = get_config_dir();
    let config_path = format!("{}/.gotify_unread_bounce.json", config_dir);
    let _ = std::fs::write(&config_path, serde_json::to_string_pretty(&cfg).unwrap());
    let _ = app.emit("tauri://unread-bounce-changed", serde_json::json!(cfg));
    debug_log!("🦘 已保存未读弹跳设置: enabled={}, amp={}px", enabled, clamped_amp);
    Ok(cfg)
}


fn default_widget_opacity() -> f64 {
    0.70
}

fn default_floating_opacity() -> f64 {
    0.92
}

fn default_desktop_opacity() -> f64 {
    0.45
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct WidgetConfig {
    pub widget_x: Option<i32>,
    pub widget_y: Option<i32>,
    pub widget_width: u32,
    pub widget_height: u32,
    #[serde(default = "default_widget_opacity")]
    pub opacity: f64,
    #[serde(default = "default_floating_opacity")]
    pub floating_opacity: f64,
    #[serde(default = "default_desktop_opacity")]
    pub desktop_opacity: f64,
    /// 按「显示器组合 + 各屏逻辑分辨率」分别记住的位置/尺寸
    #[serde(default)]
    pub placements: HashMap<String, WindowPlacement>,
}

impl Default for WidgetConfig {
    fn default() -> Self {
        WidgetConfig {
            widget_x: None,
            widget_y: None,
            widget_width: 340,
            widget_height: 240,
            opacity: 0.70,
            floating_opacity: 0.92,
            desktop_opacity: 0.45,
            placements: HashMap::new(),
        }
    }
}

fn load_widget_config_from_file() -> WidgetConfig {
    let config_dir = get_config_dir();
    let config_path = format!("{}/.gotify_widget_config.json", config_dir);
    if let Ok(content) = std::fs::read_to_string(&config_path) {
        if let Ok(mut config) = serde_json::from_str::<WidgetConfig>(&content) {
            // 防御性过滤
            if config.widget_width < 200 || config.widget_width > 800 {
                config.widget_width = 340;
            }
            if config.widget_height < 140 || config.widget_height > 800 {
                config.widget_height = 240;
            }
            if config.floating_opacity < 0.1 || config.floating_opacity > 1.0 {
                config.floating_opacity = 0.92;
            }
            if config.desktop_opacity < 0.05 || config.desktop_opacity > 1.0 {
                config.desktop_opacity = 0.45;
            }
            if let Some(x) = config.widget_x {
                if x > 10000 || x < -5000 { config.widget_x = None; }
            }
            if let Some(y) = config.widget_y {
                if y > 10000 || y < -5000 { config.widget_y = None; }
            }
            return config;
        }
    }
    WidgetConfig::default()
}

fn save_widget_config_to_file(config: &WidgetConfig) -> Result<(), String> {
    let config_dir = get_config_dir();
    let config_path = format!("{}/.gotify_widget_config.json", config_dir);
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap())
        .map_err(|e| format!("保存小组件配置失败: {}", e))
}

// ─────────────────────────────────────────────────────────────────────────────
// 显示器配置感知的窗口位置记忆
//
// 旧实现只保存一份「物理像素」坐标，并直接 set_position(Physical)：
// 1. macOS 上窗口坐标是逻辑点（point），tao 的 Physical 换算用的是「窗口当前所在屏幕」的
//    缩放系数——在 Mi monitor（2x）保存的坐标拿到虚拟屏（1x）还原，逻辑位置直接翻倍；
// 2. 显示器组合变化时 macOS 会先把窗口挪到剩余屏幕并夹紧，随后 Moved 事件又把夹紧后的
//    坐标写回配置，覆盖掉原来的位置。于是每次切换配置窗口都会漂移。
//
// 现在：
// - 以「当前显示器组合 + 各显示器逻辑分辨率」为 key（与 macOS 自己的 DisplaySets 同思路），
//   每个配置单独记录窗口所在显示器、相对该显示器左上角的逻辑点坐标和尺寸；
// - 只在配置稳定时由用户操作（移动/缩放/贴边）写入当前配置的槽位，显示器变化引起的
//   系统自动挪动全部丢弃；
// - 显示器组合变化并稳定后，自动把窗口放回该配置对应的位置。
// ─────────────────────────────────────────────────────────────────────────────

/// 进程内单调时钟（毫秒），用于抑制窗口与防抖判断
fn now_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct WindowPlacement {
    /// 显示器身份（macOS 上为 CGDisplay UUID，例如 "40160414-A135-..."）
    pub display: String,
    /// 窗口左上角相对该显示器左上角的逻辑点坐标
    pub rel_x: f64,
    pub rel_y: f64,
    /// 保存时的逻辑尺寸（点）
    #[serde(default)]
    pub width: f64,
    #[serde(default)]
    pub height: f64,
    /// 最近一次保存时间（unix 秒），用于遇到从未见过的配置时做兜底挑选
    #[serde(default)]
    pub updated_at: u64,
}

#[derive(Clone, Debug)]
struct DisplayInfo {
    key: String,
    logical_x: f64,
    logical_y: f64,
    logical_w: f64,
    logical_h: f64,
    /// 该显示器当前的缩放系数（备份因子）
    scale: f64,
}

impl DisplayInfo {
    fn token(&self) -> String {
        format!(
            "{}:{}x{}",
            self.key,
            self.logical_w.round() as i64,
            self.logical_h.round() as i64
        )
    }

    fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.logical_x
            && x < self.logical_x + self.logical_w
            && y >= self.logical_y
            && y < self.logical_y + self.logical_h
    }

    fn is_main(&self) -> bool {
        self.logical_x.abs() < 0.5 && self.logical_y.abs() < 0.5
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowKind {
    Widget,
    Shelf,
}

impl WindowKind {
    fn clamp_size(self, w: f64, h: f64) -> (f64, f64) {
        match self {
            WindowKind::Widget => (w.clamp(200.0, 800.0), h.clamp(140.0, 800.0)),
            WindowKind::Shelf => (w.max(200.0), h.max(140.0)),
        }
    }
}

static WIDGET_CFG_LOCK: Mutex<()> = Mutex::new(());
static SHELF_CFG_LOCK: Mutex<()> = Mutex::new(());

fn update_widget_config<F: FnOnce(&mut WidgetConfig)>(f: F) {
    let _guard = WIDGET_CFG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut cfg = load_widget_config_from_file();
    f(&mut cfg);
    let _ = save_widget_config_to_file(&cfg);
}

fn update_shelf_config<F: FnOnce(&mut AppShelfConfig)>(f: F) {
    let _guard = SHELF_CFG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut cfg = load_app_shelf_config_from_file();
    f(&mut cfg);
    let _ = save_app_shelf_config_to_file(&cfg);
}

fn displays_from_monitors(monitors: Vec<tauri::Monitor>) -> Vec<DisplayInfo> {
    let mut out: Vec<DisplayInfo> = Vec::with_capacity(monitors.len());
    for m in monitors {
        let scale = m.scale_factor();
        let scale = if scale > 0.1 { scale } else { 1.0 };
        let pos = m.position();
        let size = m.size();
        let logical_x = pos.x as f64 / scale;
        let logical_y = pos.y as f64 / scale;
        let logical_w = size.width as f64 / scale;
        let logical_h = size.height as f64 / scale;

        // macOS 用显示器 UUID 作为稳定身份：同一块屏换分辨率/重启都不变
        #[cfg(target_os = "macos")]
        let key = macos_window::display_uuid_for_bounds(logical_x, logical_y, logical_w, logical_h)
            .unwrap_or_else(|| format!("unknown@{}+{}", logical_x.round() as i64, logical_y.round() as i64));

        // 其他平台退化为设备名（Windows 的 \\.\DISPLAYn），再不行用原点
        #[cfg(target_os = "windows")]
        let key = m
            .name()
            .cloned()
            .unwrap_or_else(|| format!("display@{}+{}", logical_x.round() as i64, logical_y.round() as i64));

        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let key = format!("display@{}+{}", logical_x.round() as i64, logical_y.round() as i64);

        out.push(DisplayInfo { key, logical_x, logical_y, logical_w, logical_h, scale });
    }
    out.sort_by(|a, b| {
        a.logical_x
            .partial_cmp(&b.logical_x)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.logical_y.partial_cmp(&b.logical_y).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.key.cmp(&b.key))
    });
    out
}

fn config_key_from_displays(displays: &[DisplayInfo]) -> String {
    let mut tokens: Vec<String> = displays.iter().map(|d| d.token()).collect();
    tokens.sort();
    tokens.join("|")
}

fn display_by_key<'a>(displays: &'a [DisplayInfo], key: &str) -> Option<&'a DisplayInfo> {
    displays.iter().find(|d| d.key == key)
}

fn display_containing<'a>(displays: &'a [DisplayInfo], x: f64, y: f64) -> Option<&'a DisplayInfo> {
    displays.iter().find(|d| d.contains(x, y))
}

fn distance_to_display(d: &DisplayInfo, x: f64, y: f64) -> f64 {
    let cx = x.clamp(d.logical_x, d.logical_x + d.logical_w);
    let cy = y.clamp(d.logical_y, d.logical_y + d.logical_h);
    ((x - cx).powi(2) + (y - cy).powi(2)).sqrt()
}

fn nearest_display<'a>(displays: &'a [DisplayInfo], x: f64, y: f64) -> Option<&'a DisplayInfo> {
    displays.iter().min_by(|a, b| {
        distance_to_display(a, x, y)
            .partial_cmp(&distance_to_display(b, x, y))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.key.cmp(&b.key))
    })
}

fn main_display<'a>(displays: &'a [DisplayInfo]) -> Option<&'a DisplayInfo> {
    displays.iter().find(|d| d.is_main()).or_else(|| displays.first())
}

/// 把相对坐标限制在显示器范围内：纵向必须完整可见（与原生 constrainFrameRect 一致），
/// 横向允许像原来一样略微探出屏幕边缘，但至少保留 48pt 可点击区域。
fn clamp_rel(rel_x: f64, rel_y: f64, win_w: f64, win_h: f64, d: &DisplayInfo) -> (f64, f64) {
    let min_x = -(win_w - 48.0).max(0.0);
    let max_x = (d.logical_w - 48.0).max(min_x);
    let x = rel_x.clamp(min_x, max_x);
    let max_y = (d.logical_h - win_h).max(0.0);
    let y = rel_y.clamp(0.0, max_y);
    (x, y)
}

fn legacy_size(kind: WindowKind) -> (f64, f64) {
    match kind {
        WindowKind::Widget => {
            let cfg = load_widget_config_from_file();
            (
                cfg.widget_width.clamp(200, 800) as f64,
                cfg.widget_height.clamp(140, 800) as f64,
            )
        }
        WindowKind::Shelf => {
            let cfg = load_app_shelf_config_from_file();
            (cfg.window_width.max(200) as f64, cfg.window_height.max(140) as f64)
        }
    }
}

/// 旧版本保存的全局坐标（按物理像素写进去的，迁移时需按目标屏幕缩放系数换算回逻辑点）
fn legacy_position(kind: WindowKind) -> Option<(f64, f64)> {
    match kind {
        WindowKind::Widget => {
            let cfg = load_widget_config_from_file();
            match (cfg.widget_x, cfg.widget_y) {
                (Some(x), Some(y)) if (-5000..=10000).contains(&x) && (-5000..=10000).contains(&y) => {
                    Some((x as f64, y as f64))
                }
                _ => None,
            }
        }
        WindowKind::Shelf => {
            let cfg = load_app_shelf_config_from_file();
            match (cfg.window_x, cfg.window_y) {
                (Some(x), Some(y)) if (-5000..=10000).contains(&x) && (-5000..=10000).contains(&y) => {
                    Some((x as f64, y as f64))
                }
                _ => None,
            }
        }
    }
}

fn load_placements(kind: WindowKind) -> HashMap<String, WindowPlacement> {
    match kind {
        WindowKind::Widget => load_widget_config_from_file().placements,
        WindowKind::Shelf => load_app_shelf_config_from_file().placements,
    }
}

fn store_placement(kind: WindowKind, config_key: &str, placement: WindowPlacement) {
    let w = placement.width.round() as u32;
    let h = placement.height.round() as u32;
    match kind {
        WindowKind::Widget => update_widget_config(|cfg| {
            cfg.widget_width = w;
            cfg.widget_height = h;
            cfg.placements.insert(config_key.to_string(), placement);
        }),
        WindowKind::Shelf => update_shelf_config(|cfg| {
            cfg.window_width = w;
            cfg.window_height = h;
            cfg.placements.insert(config_key.to_string(), placement);
        }),
    }
}

fn window_logical_rect(ww: &tauri::WebviewWindow) -> Option<(f64, f64, f64, f64)> {
    let scale = ww.scale_factor().ok()?;
    let scale = if scale > 0.1 { scale } else { 1.0 };
    let pos = ww.outer_position().ok()?;
    let size = ww.outer_size().ok()?;
    Some((
        pos.x as f64 / scale,
        pos.y as f64 / scale,
        size.width as f64 / scale,
        size.height as f64 / scale,
    ))
}

/// 以逻辑点坐标移动窗口。
/// tao 的 `set_position(Physical)` 会用「窗口当前所在屏幕」的 scale_factor 除回逻辑点；
/// 这里用同一个 scale 把目标逻辑坐标乘成 Physical，换算结果恰好等于目标逻辑点，
/// 不受窗口当前在哪块屏幕、各屏幕缩放是否一致的影响。
fn set_logical_position(ww: &tauri::WebviewWindow, logical_x: f64, logical_y: f64) {
    let scale = ww.scale_factor().unwrap_or(1.0);
    let scale = if scale > 0.1 { scale } else { 1.0 };
    let _ = ww.set_position(tauri::Position::Physical(tauri::PhysicalPosition {
        x: (logical_x * scale).round() as i32,
        y: (logical_y * scale).round() as i32,
    }));
}

fn apply_placement(
    ww: &tauri::WebviewWindow,
    kind: WindowKind,
    placement: &WindowPlacement,
    displays: &[DisplayInfo],
) -> bool {
    let Some(d) = display_by_key(displays, &placement.display) else {
        return false;
    };
    let (w, h) = if placement.width > 0.0 && placement.height > 0.0 {
        kind.clamp_size(placement.width, placement.height)
    } else {
        legacy_size(kind)
    };
    // 先尺寸后位置：AppKit 改尺寸时以左下角为锚点，会临时改变 top-left，
    // 之后按左上角重新定位才能落到准确坐标。
    let _ = ww.set_size(tauri::Size::Logical(tauri::LogicalSize { width: w, height: h }));
    let (rel_x, rel_y) = clamp_rel(placement.rel_x, placement.rel_y, w, h, d);
    let target_x = d.logical_x + rel_x;
    let target_y = d.logical_y + rel_y;
    debug_log!(
        "🎯 apply {:?}: display={} rel=({:.1},{:.1}) size={}x{} -> logical=({:.1},{:.1}) window_scale={:.1} rect_before={:?}",
        kind, d.key, rel_x, rel_y, w, h, target_x, target_y, ww.scale_factor().unwrap_or(1.0), window_logical_rect(ww)
    );
    set_logical_position(ww, target_x, target_y);
    true
}

fn key_display_ids(key: &str) -> Vec<&str> {
    let mut ids: Vec<&str> = key
        .split('|')
        .filter_map(|token| token.split(':').next())
        .filter(|id| !id.is_empty())
        .collect();
    ids.sort();
    ids
}

/// `prev_key` 为切换前的显示器配置 key（仅在刚发生配置切换时传入）。
/// 同一组显示器只改分辨率时沿用切换前的布局；否则优先使用当前主屏上的布局，
/// 绝不把从未见过的配置默认丢到副屏（尤其是不可见的虚拟屏）上。
fn resolve_placement(
    kind: WindowKind,
    displays: &[DisplayInfo],
    config_key: &str,
    prev_key: Option<&str>,
) -> Option<WindowPlacement> {
    if displays.is_empty() || config_key.is_empty() {
        return None;
    }
    let mut placements = load_placements(kind);
    if let Some(p) = placements.get(config_key) {
        if display_by_key(displays, &p.display).is_some() {
            return Some(p.clone());
        }
    }

    let (legacy_w, legacy_h) = legacy_size(kind);
    let main = main_display(displays)?;

    // 优先级：
    // 1. 同一组屏幕（只变分辨率）→ 切换前配置的布局
    // 2. 当前主屏上最新的布局
    // 3. 旧字段迁移 / 主屏居中
    let from_prev = prev_key
        .filter(|pk| *pk != config_key && key_display_ids(pk) == key_display_ids(config_key))
        .and_then(|pk| placements.get(pk))
        .filter(|p| display_by_key(displays, &p.display).is_some())
        .cloned();
    let candidate: Option<WindowPlacement> = from_prev.or_else(|| {
        placements
            .values()
            .filter(|p| p.display == main.key)
            .max_by_key(|p| p.updated_at)
            .cloned()
    });

    let (display_key, mut base_w, mut base_h, rel_x, rel_y) = if let Some(c) = candidate {
        let (cw, ch) = if c.width > 0.0 && c.height > 0.0 {
            kind.clamp_size(c.width, c.height)
        } else {
            (legacy_w, legacy_h)
        };
        let target = display_by_key(displays, &c.display).unwrap_or(main);
        (target.key.clone(), cw, ch, c.rel_x, c.rel_y)
    } else if let Some((lx, ly)) = legacy_position(kind) {
        // 旧字段是按「物理像素」存的（logical * 当时窗口所在屏幕的 scale），
        // 迁移时按目标显示器的 scale 除回逻辑点，避免位置翻倍。
        let (lw, lh) = (legacy_w, legacy_h);
        let cx = lx + (lw * 0.25);
        let cy = ly + (lh * 0.25);
        let target = display_containing(displays, cx, cy)
            .or_else(|| nearest_display(displays, cx, cy))
            .unwrap_or(main);
        let scale = if target.scale > 0.1 { target.scale } else { 1.0 };
        let logical_x = lx / scale;
        let logical_y = ly / scale;
        let rel_y = logical_y - target.logical_y;
        (
            target.key.clone(),
            lw,
            lh,
            logical_x - target.logical_x,
            rel_y,
        )
    } else {
        // 全新安装：主屏居中（保持旧的 center 行为）
        let (lw, lh) = (legacy_w, legacy_h);
        (
            main.key.clone(),
            lw,
            lh,
            (main.logical_w - lw) / 2.0,
            (main.logical_h - lh) / 2.0,
        )
    };

    let Some(display) = display_by_key(displays, &display_key) else {
        return None;
    };
    (base_w, base_h) = kind.clamp_size(base_w, base_h);
    let (rel_x, rel_y) = clamp_rel(rel_x, rel_y, base_w, base_h, display);
    let placement = WindowPlacement {
        display: display.key.clone(),
        rel_x,
        rel_y,
        width: base_w,
        height: base_h,
        updated_at: unix_seconds(),
    };
    placements.insert(config_key.to_string(), placement.clone());
    match kind {
        WindowKind::Widget => update_widget_config(|cfg| {
            // 只在该槽位不存在时写入，避免覆盖并发保存的更新位置
            cfg.placements
                .entry(config_key.to_string())
                .or_insert_with(|| placement.clone());
        }),
        WindowKind::Shelf => update_shelf_config(|cfg| {
            cfg.placements
                .entry(config_key.to_string())
                .or_insert_with(|| placement.clone());
        }),
    }
    Some(placement)
}

/// 用户操作结束后，把窗口当前位置记到「当前显示器组合」的槽位里。
fn record_user_placement(
    ww: &tauri::WebviewWindow,
    kind: WindowKind,
    displays: &[DisplayInfo],
    config_key: &str,
) {
    if displays.is_empty() || config_key.is_empty() {
        return;
    }
    let Some((lx, ly, lw, lh)) = window_logical_rect(ww) else {
        return;
    };
    let cx = lx + lw / 2.0;
    let cy = ly + lh / 2.0;
    let Some(d) = display_containing(displays, cx, cy).or_else(|| nearest_display(displays, cx, cy)) else {
        return;
    };
    let (w, h) = kind.clamp_size(lw, lh);
    let (rel_x, rel_y) = clamp_rel(lx - d.logical_x, ly - d.logical_y, w, h, d);
    let placement = WindowPlacement {
        display: d.key.clone(),
        rel_x,
        rel_y,
        width: w,
        height: h,
        updated_at: unix_seconds(),
    };
    debug_log!(
        "📍 record user placement {:?}: key={} display={} rel=({:.1},{:.1}) size={}x{}",
        kind, config_key, d.key, rel_x, rel_y, w, h
    );
    store_placement(kind, config_key, placement);
}

/// 记录用户缩放（只更新当前配置槽位的尺寸；位置不动）
fn record_user_size(kind: WindowKind, config_key: &str, w: u32, h: u32) {
    match kind {
        WindowKind::Widget => update_widget_config(|cfg| {
            cfg.widget_width = w;
            cfg.widget_height = h;
            if let Some(p) = cfg.placements.get_mut(config_key) {
                p.width = w as f64;
                p.height = h as f64;
                p.updated_at = unix_seconds();
            }
        }),
        WindowKind::Shelf => update_shelf_config(|cfg| {
            cfg.window_width = w;
            cfg.window_height = h;
            if let Some(p) = cfg.placements.get_mut(config_key) {
                p.width = w as f64;
                p.height = h as f64;
                p.updated_at = unix_seconds();
            }
        }),
    }
}

fn extend_suppress_save(state: &AppState, ms: u64) {
    let target = now_ms() + ms;
    let _ = state.suppress_save_until_ms.fetch_max(target, Ordering::SeqCst);
}

fn current_config_key_for_app(app: &tauri::AppHandle) -> Option<String> {
    let ww = app
        .get_webview_window("main")
        .or_else(|| app.get_webview_window("app_shelf"))?;
    let displays = displays_from_monitors(ww.available_monitors().unwrap_or_default());
    if displays.is_empty() {
        return None;
    }
    Some(config_key_from_displays(&displays))
}

fn reconcile_window(app: &tauri::AppHandle, ww: &tauri::WebviewWindow, kind: WindowKind, prev_sig: Option<&str>) {
    let displays = displays_from_monitors(ww.available_monitors().unwrap_or_default());
    if displays.is_empty() {
        return;
    }
    let key = config_key_from_displays(&displays);
    let Some(placement) = resolve_placement(kind, &displays, &key, prev_sig) else {
        return;
    };
    {
        let state: tauri::State<AppState> = app.state();
        extend_suppress_save(&state, 1500);
    }
    apply_placement(ww, kind, &placement, &displays);
}

/// 显示器组合稳定后，把所有窗口放回该组合对应的位置。
/// `prev_sig` 是切换前的显示器配置 key：同一组屏幕只改分辨率时，新配置默认沿用这份布局。
fn reconcile_all_windows(app: &tauri::AppHandle, prev_sig: Option<&str>) {
    for (label, kind) in [("main", WindowKind::Widget), ("app_shelf", WindowKind::Shelf)] {
        if let Some(ww) = app.get_webview_window(label) {
            reconcile_window(app, &ww, kind, prev_sig);
        }
    }
}

/// 显示器组合稳定后，如果某个窗口因为系统重排/过渡被挪到了离该配置记录位置很远的地方
/// （例如四角之一），把它拉回记录位置。小偏差（菜单栏约束等 <80pt）不处理，避免抖动。
fn heal_drifted_windows(app: &tauri::AppHandle, stable_sig: &str) {
    for (label, kind) in [("main", WindowKind::Widget), ("app_shelf", WindowKind::Shelf)] {
        let Some(ww) = app.get_webview_window(label) else {
            continue;
        };
        let displays = displays_from_monitors(ww.available_monitors().unwrap_or_default());
        if displays.is_empty() {
            continue;
        }
        let key = config_key_from_displays(&displays);
        if key != stable_sig {
            continue;
        }
        let Some(placement) = load_placements(kind).get(&key).cloned() else {
            continue;
        };
        let Some(d) = display_by_key(&displays, &placement.display) else {
            continue;
        };
        let (w, h) = if placement.width > 0.0 && placement.height > 0.0 {
            kind.clamp_size(placement.width, placement.height)
        } else {
            legacy_size(kind)
        };
        let (rel_x, rel_y) = clamp_rel(placement.rel_x, placement.rel_y, w, h, d);
        let expected_x = d.logical_x + rel_x;
        let expected_y = d.logical_y + rel_y;
        let Some((ax, ay, _, _)) = window_logical_rect(&ww) else {
            continue;
        };
        if (ax - expected_x).abs() > 80.0 || (ay - expected_y).abs() > 80.0 {
            debug_log!(
                "🩹 self-heal {:?}: actual=({:.1},{:.1}) expected=({:.1},{:.1})",
                kind, ax, ay, expected_x, expected_y
            );
            {
                let state: tauri::State<AppState> = app.state();
                extend_suppress_save(&state, 1500);
            }
            apply_placement(&ww, kind, &placement, &displays);
        }
    }
}

/// 轮询显示器集合与各屏逻辑分辨率；变化后等它稳定 700ms 再恢复布局。
/// 变化期间及恢复后的一小段时间抑制保存，避免 macOS 搬迁窗口的中间坐标污染配置。
fn start_display_watcher(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(1800)).await;
        let mut last_sig = String::new();
        let mut reconciled_sig = String::new();
        let mut pending_sig: Option<String> = None;
        let mut pending_since = std::time::Instant::now();
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            #[cfg(target_os = "macos")]
            if macos_window::display_is_asleep() {
                continue;
            }
            let Some(sig) = current_config_key_for_app(&app) else {
                continue;
            };
            if sig != last_sig {
                debug_log!("🖥️ display config changed: {}", sig);
                last_sig = sig.clone();
                pending_sig = Some(sig);
                pending_since = std::time::Instant::now();
                {
                    let state: tauri::State<AppState> = app.state();
                    state.display_change_seq.fetch_add(1, Ordering::SeqCst);
                    extend_suppress_save(&state, 1600);
                }
                continue;
            }
            if let Some(ref ps) = pending_sig {
                if *ps == sig && pending_since.elapsed() >= std::time::Duration::from_millis(700) {
                    pending_sig = None;
                    if sig != reconciled_sig {
                        debug_log!("♻️ reconcile stable config: {} (prev={})", sig, reconciled_sig);
                        let prev = if reconciled_sig.is_empty() { None } else { Some(reconciled_sig.as_str()) };
                        reconcile_all_windows(&app, prev);
                        reconciled_sig = sig.clone();
                        {
                            let state: tauri::State<AppState> = app.state();
                            extend_suppress_save(&state, 900);
                            {
                                let mut stable = state
                                    .stable_config_sig
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                *stable = reconciled_sig.clone();
                            }
                        }
                    }
                }
            }
            // 配置稳定、抑制期已过、且用户没有在拖动时，纠正被系统挪到别处的窗口
            if sig == reconciled_sig {
                let now = now_ms();
                let can_heal = {
                    let state: tauri::State<AppState> = app.state();
                    now >= state.suppress_save_until_ms.load(Ordering::SeqCst)
                        && now.saturating_sub(state.last_move_event_ms.load(Ordering::SeqCst)) >= 1600
                };
                if can_heal {
                    heal_drifted_windows(&app, &sig);
                }
            }
        }
    });
}

struct AppState {
    config: Arc<Mutex<Option<ConnectionConfig>>>,
    ws_running: Arc<Mutex<bool>>,
    ws_status: Arc<Mutex<String>>,
    tray_icon: Arc<Mutex<Option<TrayIcon>>>,
    pin_menu_item: Arc<Mutex<Option<tauri::menu::MenuItem<tauri::Wry>>>>,
    toggle_menu_item: Arc<Mutex<Option<tauri::menu::MenuItem<tauri::Wry>>>>,
    dock_menu_item: Arc<Mutex<Option<tauri::menu::MenuItem<tauri::Wry>>>>,
    /// 启动期间抑制位置与尺寸保存，防止过渡过程中的中间事件污染持久化坐标
    is_suppressing_save: Arc<AtomicBool>,
    /// 小组件移动防抖持久化令牌
    widget_move_debounce_token: Arc<AtomicU64>,
    /// 窗口缩放防抖持久化令牌
    widget_resize_debounce_token: Arc<AtomicU64>,
    /// 显示器组合变化序号：每次检测到显示器集合/分辨率变化时自增
    display_change_seq: Arc<AtomicU64>,
    /// now_ms() 小于该值时，不把窗口事件写入持久化配置（显示器重排/程序主动定位期间）
    suppress_save_until_ms: Arc<AtomicU64>,
    /// 最近一次「稳定并已恢复布局」的显示器配置 key；只有等于它的窗口事件才允许写入
    stable_config_sig: Arc<Mutex<String>>,
    /// 最近一次收到窗口 Moved 事件的时间（now_ms），用于避免在拖动/过渡期间与系统抢窗口
    last_move_event_ms: Arc<AtomicU64>,
    /// 唤醒/网络恢复时打断 WebSocket 退避等待
    ws_retry_notify: Arc<tokio::sync::Notify>,
}

fn request_ws_retry_if_needed(app: &tauri::AppHandle) {
    let state: tauri::State<AppState> = app.state();
    let running = *state.ws_running.lock().unwrap();
    let connected = state.ws_status.lock().map(|s| s.as_str() == "connected").unwrap_or(false);
    if running && !connected {
        state.ws_retry_notify.notify_one();
    }
}

fn emit_status(app: &tauri::AppHandle, ws_status: &Arc<Mutex<String>>, status: &str) {
    if let Ok(mut lock) = ws_status.lock() {
        *lock = status.to_string();
    }
    let _ = app.emit("websocket-status", status);
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.emit("websocket-status", status);
    }
}

fn get_dock_menu_text(show_in_dock: bool) -> &'static str {
    if cfg!(target_os = "macos") {
        if show_in_dock {
            "🍎 隐藏 Dock 图标"
        } else {
            "🍎 显示 Dock 图标"
        }
    } else {
        if show_in_dock {
            "🪟 隐藏任务栏图标"
        } else {
            "🪟 显示任务栏图标"
        }
    }
}

// 获取跨平台的配置目录
fn get_config_dir() -> String {
    #[cfg(target_os = "windows")]
    {
        std::env::var("APPDATA")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_else(|_| ".".to_string())
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::env::var("HOME").unwrap_or_else(|_| ".".to_string())
    }
}

#[tauri::command]
async fn save_config_to_file(
    state: State<'_, AppState>,
    server_url: String,
    client_token: String,
) -> Result<String, String> {
    let config = ConnectionConfig {
        server_url,
        client_token,
    };

    let mut state_config = state.config.lock().unwrap();
    *state_config = Some(config.clone());

    // 保存到文件
    let config_dir = get_config_dir();
    let config_path = format!("{}/.gotify_config.json", config_dir);

    match std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()) {
        Ok(_) => {
            println!("✅ 配置已保存到文件: {}", config_path);
            Ok("Configuration saved successfully".to_string())
        },
        Err(e) => {
            eprintln!("❌ 保存配置失败: {}", e);
            Err(format!("Failed to save config: {}", e))
        }
    }
}

#[tauri::command]
async fn test_settings_window(app: tauri::AppHandle) -> Result<(), String> {
    println!("🧪 测试调用设置窗口...");
    show_settings_window(app).await
}

#[tauri::command]
async fn get_system_theme() -> Result<String, String> {
    println!("🎨 获取系统主题...");

    #[cfg(target_os = "macos")]
    {
        // macOS 主题检测
        use std::process::Command;

        let output = Command::new("defaults")
            .args(&["read", "-g", "AppleInterfaceStyle"])
            .output();

        match output {
            Ok(result) if result.status.success() => {
                let theme = String::from_utf8_lossy(&result.stdout).trim().to_string();
                if theme == "Dark" {
                    println!("🌙 检测到 macOS 深色模式");
                    Ok("dark".to_string())
                } else {
                    println!("☀️ 检测到 macOS 浅色模式");
                    Ok("light".to_string())
                }
            }
            _ => {
                println!("☀️ macOS 主题检测失败或为浅色模式");
                Ok("light".to_string())
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        // Windows 主题检测 - 使用注册表
        use winreg::RegKey;
        use winreg::enums::*;

        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let key_result = hkcu.open_subkey_with_flags(
            "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize",
            KEY_READ
        );

        match key_result {
            Ok(key) => {
                match key.get_value::<u32, _>("AppsUseLightTheme") {
                    Ok(value) => {
                        if value == 0 {
                            println!("🌙 检测到 Windows 深色模式");
                            Ok("dark".to_string())
                        } else {
                            println!("☀️ 检测到 Windows 浅色模式");
                            Ok("light".to_string())
                        }
                    }
                    Err(_) => {
                        println!("⚠️ Windows 主题检测失败，使用默认浅色模式");
                        Ok("light".to_string())
                    }
                }
            }
            Err(_) => {
                println!("⚠️ Windows 注册表访问失败，使用默认浅色模式");
                Ok("light".to_string())
            }
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        // Linux 等其他系统 - 简单的默认值
        println!("☀️ 非 macOS/Windows 系统，使用默认浅色模式");
        Ok("light".to_string())
    }
}

#[tauri::command]
async fn show_settings_window(app: tauri::AppHandle) -> Result<(), String> {
    // 检查是否已有设置窗口
    if let Some(window) = app.get_webview_window("settings") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        return Ok(());
    }

    // 创建设置窗口
    let _settings_window = tauri::WebviewWindowBuilder::new(
        &app,
        "settings",
        tauri::WebviewUrl::App("settings.html".into())
    )
    .title("Gotify 设置")
    .inner_size(800.0, 600.0)
    .min_inner_size(700.0, 500.0)
    .center()
    .build()
    .map_err(|e| format!("Failed to create settings window: {}", e))?;

    Ok(())
}

fn load_config_from_file() -> Option<ConnectionConfig> {
    let config_dir = get_config_dir();
    let config_path = format!("{}/.gotify_config.json", config_dir);

    match std::fs::read_to_string(&config_path) {
        Ok(content) => {
            match serde_json::from_str::<ConnectionConfig>(&content) {
                Ok(config) => {
                    println!("✅ 从文件加载配置成功: {}", config_path);
                    Some(config)
                },
                Err(e) => {
                    eprintln!("❌ 解析配置文件失败: {}", e);
                    // 如果配置文件解析失败，尝试从环境变量加载
                    load_config_from_env()
                }
            }
        },
        Err(_) => {
            println!("ℹ️ 未找到配置文件，尝试从环境变量加载");
            load_config_from_env()
        }
    }
}

fn load_config_from_env() -> Option<ConnectionConfig> {
    let server_url = std::env::var("GOTIFY_SERVER_URL")
        .or_else(|_| std::env::var("GOTIFY_URL"))
        .unwrap_or_else(|_| "http://localhost:8080".to_string());

    let client_token = std::env::var("GOTIFY_CLIENT_TOKEN")
        .or_else(|_| std::env::var("GOTIFY_TOKEN"))
        .unwrap_or_else(|_| "".to_string());

    // 只有当Token不为空时才返回配置
    if !client_token.is_empty() {
        println!("✅ 从环境变量加载配置成功");
        Some(ConnectionConfig {
            server_url,
            client_token,
        })
    } else {
        println!("ℹ️ 未找到有效的配置，请通过设置界面配置");
        None
    }
}

#[tauri::command]
async fn get_config(state: State<'_, AppState>) -> Result<Option<ConnectionConfig>, String> {
    let config = state.config.lock().unwrap();
    Ok(config.clone())
}

#[tauri::command]
async fn save_config(
    state: State<'_, AppState>,
    server_url: String,
    client_token: String,
) -> Result<String, String> {
    save_config_to_file(state, server_url, client_token).await
}

#[tauri::command]
async fn test_connection(
    server_url: String,
    client_token: String,
) -> Result<String, String> {
    // 构建 WebSocket URL
    let ws_url = {
        let server_url = server_url.trim_end_matches('/');
        let protocol = if server_url.starts_with("https://") {
            "wss://"
        } else {
            "ws://"
        };
        let host = server_url
            .trim_start_matches("https://")
            .trim_start_matches("http://");
        debug_log!("🧪 测试连接到: {}{}/stream", protocol, host);
        format!("{}{}/stream?token={}", protocol, host, client_token)
    };

    // 尝试解析 URL
    let url = url::Url::parse(&ws_url)
        .map_err(|e| format!("URL 解析失败: {}", e))?;

    // 尝试连接 WebSocket
    match tokio::time::timeout(
        std::time::Duration::from_secs(10),
        connect_async(url)
    ).await {
        Ok(Ok((ws_stream, _))) => {
            println!("✅ WebSocket 连接测试成功");
            drop(ws_stream); // 立即关闭测试连接
            Ok("连接成功".to_string())
        }
        Ok(Err(e)) => {
            eprintln!("❌ WebSocket 连接失败: {}", e);
            let err_str = e.to_string();
            // 将常见系统网络错误翻译成友好提示
            let friendly = if err_str.contains("os error 65") || err_str.contains("No route to host") {
                "网络不可达（No route to host）。请检查：\n① 服务器是否开机/在线\n② 本机与服务器的网络是否连通".to_string()
            } else if err_str.contains("os error 61") || err_str.contains("Connection refused") {
                "连接被拒绝（Connection refused）。请检查：\n① Gotify 服务器进程是否运行\n② 端口号是否正确".to_string()
            } else if err_str.contains("os error 60") || err_str.contains("Operation timed out") {
                "连接超时，服务器未响应。请检查服务器地址是否可访问".to_string()
            } else if err_str.contains("os error 50") || err_str.contains("Network is down") {
                "本机网络已断开，请检查 Wi-Fi 或网线连接".to_string()
            } else if err_str.contains("401") || err_str.contains("Unauthorized") {
                "认证失败（401）。请检查客户端 Token 是否正确".to_string()
            } else if err_str.contains("DNS") || err_str.contains("failed to lookup") {
                "DNS 解析失败，无法找到服务器。请检查服务器地址".to_string()
            } else {
                format!("连接失败: {}。\n请检查服务器地址和 Token 是否正确", e)
            };
            Err(friendly)
        }
        Err(_) => {
            eprintln!("❌ 连接超时");
            Err("连接超时（10秒），服务器未响应。请检查服务器地址是否可访问".to_string())
        }
    }
}

#[tauri::command]
async fn start_websocket(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let config = {
        let cfg = state.config.lock().unwrap();
        cfg.clone()
    };

    let config = config.ok_or("No configuration found. Please configure first.")?;
    
    let mut ws_running = state.ws_running.lock().unwrap();
    if *ws_running {
        return Err("WebSocket is already running".to_string());
    }
    *ws_running = true;
    drop(ws_running);

    let ws_running_clone = state.ws_running.clone();
    let ws_status_clone = state.ws_status.clone();
    let ws_retry_clone = state.ws_retry_notify.clone();

    tokio::spawn(async move {
        if let Err(e) = run_websocket(app, config, ws_running_clone, ws_status_clone, ws_retry_clone).await {
            eprintln!("WebSocket error: {}", e);
        }
    });

    Ok("WebSocket connection started".to_string())
}

#[tauri::command]
async fn stop_websocket(app: tauri::AppHandle, state: State<'_, AppState>) -> Result<String, String> {
    let mut ws_running = state.ws_running.lock().unwrap();
    *ws_running = false;
    emit_status(&app, &state.ws_status, "disconnected");
    Ok("WebSocket connection stopped".to_string())
}

#[tauri::command]
async fn is_websocket_running(state: State<'_, AppState>) -> Result<bool, String> {
    let ws_running = state.ws_running.lock().unwrap();
    Ok(*ws_running)
}

#[tauri::command]
async fn get_connection_status(state: State<'_, AppState>) -> Result<String, String> {
    let status = state.ws_status.lock().unwrap();
    Ok(status.clone())
}

#[tauri::command]
async fn request_reconnect(state: State<'_, AppState>) -> Result<(), String> {
    let running = *state.ws_running.lock().unwrap();
    let connected = state.ws_status.lock().map(|s| s.as_str() == "connected").unwrap_or(false);
    if running && !connected {
        state.ws_retry_notify.notify_one();
    }
    Ok(())
}

#[tauri::command]
async fn snap_window_to_edge(
    app: tauri::AppHandle,
    edge: String,
) -> Result<(), String> {
    let window = app.get_webview_window("main").ok_or("无法获取主窗口")?;
    let displays = displays_from_monitors(window.available_monitors().unwrap_or_default());
    let config_key = config_key_from_displays(&displays);
    let Some((lx, ly, lw, lh)) = window_logical_rect(&window) else {
        return Ok(());
    };
    let cx = lx + lw / 2.0;
    let cy = ly + lh / 2.0;
    let Some(display) = display_containing(&displays, cx, cy)
        .or_else(|| nearest_display(&displays, cx, cy))
    else {
        return Ok(());
    };
    // 与旧实现一致：吸附后略微探出屏幕边缘 7pt
    let border_offset = 7.0;
    let target_rel_x = match edge.as_str() {
        "left" => -border_offset,
        "right" => display.logical_w - lw + border_offset,
        _ => lx - display.logical_x,
    };
    let (rel_x, rel_y) = clamp_rel(target_rel_x, ly - display.logical_y, lw, lh, display);
    {
        let state: tauri::State<AppState> = app.state();
        extend_suppress_save(&state, 1200);
    }
    set_logical_position(&window, display.logical_x + rel_x, display.logical_y + rel_y);
    store_placement(
        WindowKind::Widget,
        &config_key,
        WindowPlacement {
            display: display.key.clone(),
            rel_x,
            rel_y,
            width: lw,
            height: lh,
            updated_at: unix_seconds(),
        },
    );
    Ok(())
}



async fn run_websocket(
    app: tauri::AppHandle,
    config: ConnectionConfig,
    ws_running: Arc<Mutex<bool>>,
    ws_status: Arc<Mutex<String>>,
    ws_retry_notify: Arc<tokio::sync::Notify>,
) -> Result<(), Box<dyn std::error::Error>> {
    // 构建 WebSocket URL
    let ws_url = {
        let server_url = config.server_url.trim_end_matches('/');
        let protocol = if server_url.starts_with("https://") {
            "wss://"
        } else {
            "ws://"
        };
        let host = server_url
            .trim_start_matches("https://")
            .trim_start_matches("http://");
        debug_log!("Connecting to WebSocket: {}{}/stream", protocol, host);
        format!("{}{}/stream?token={}", protocol, host, config.client_token)
    };

    let url = url::Url::parse(&ws_url)?;

    let mut reconnect_attempt = 0u32;

    while *ws_running.lock().unwrap() {
        if reconnect_attempt > 0 {
            println!("🔄 尝试重连中 (第 {} 次)...", reconnect_attempt);
            emit_status(&app, &ws_status, "reconnecting");
        } else {
            println!("🔌 正在建立 WebSocket 连接...");
            emit_status(&app, &ws_status, "connecting");
        }

        match connect_async(url.clone()).await {
            Ok((ws_stream, _)) => {
                println!("✅ WebSocket 连接建立成功");
                reconnect_attempt = 0;
                emit_status(&app, &ws_status, "connected");

                let (mut write, mut read) = ws_stream.split();
                let mut ping_interval = tokio::time::interval(std::time::Duration::from_secs(15));
                ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

                loop {
                    if !*ws_running.lock().unwrap() {
                        println!("⏹️ 收到停止 WebSocket 指令");
                        break;
                    }

                    tokio::select! {
                        _ = ping_interval.tick() => {
                            if let Err(e) = write.send(Message::Ping(vec![])).await {
                                eprintln!("⚠️ 发送 Ping 失败: {}, 准备重连", e);
                                break;
                            }
                        }
                        msg = tokio::time::timeout(std::time::Duration::from_secs(45), read.next()) => {
                            match msg {
                                Ok(Some(Ok(Message::Text(text)))) => {

                                    // 解析 Gotify 消息
                                    if let Ok(gotify_msg) = serde_json::from_str::<GotifyMessage>(&text) {
                                        debug_log!("📨 收到 Gotify 消息: {} (priority={})", gotify_msg.title, gotify_msg.priority);

                                        let sound_cfg = load_sound_config_from_file();
                                        let should_sound = sound_cfg.sound_enabled && gotify_msg.priority >= sound_cfg.min_priority;

                                        // 发送 macOS / 系统通知
                                        use tauri_plugin_notification::NotificationExt;

                                        let mut notification = app.notification().builder();
                                        notification = notification
                                            .title(&gotify_msg.title)
                                            .body(&gotify_msg.message);

                                        if should_sound {
                                            debug_log!("🔔 为通知添加默认系统声音");
                                            notification = notification.sound("default");
                                        }

                                        match notification.show() {
                                            Ok(_) => debug_log!("✅ 系统通知已生成"),
                                            Err(e) => eprintln!("❌ 发送通知失败: {:?}", e),
                                        }

                                        // 发送消息到前端主窗口
                                        if let Some(window) = app.get_webview_window("main") {
                                            let mut payload = serde_json::to_value(&gotify_msg).unwrap_or_default();
                                            if let Some(obj) = payload.as_object_mut() {
                                                obj.insert("should_play_sound".to_string(), serde_json::Value::Bool(should_sound));
                                            }
                                            match window.emit("gotify-message", &payload) {
                                                Ok(_) => debug_log!("✅ 消息已推送到前端"),
                                                Err(e) => eprintln!("❌ 推送失败: {}", e),
                                            }
                                        } else {
                                            eprintln!("❌ 无法找到主窗口");
                                        }

                                        // 自动识别验证码并只把验证码本身写入剪贴板
                                        if load_autocopy_config_from_file().enabled {
                                            if let Some(code) = extract_verification_code(&gotify_msg.title, &gotify_msg.message) {
                                                match copy_text_to_clipboard(&code) {
                                                    Ok(_) => {
                                                        println!("📋 已自动复制验证码 (通知 #{})", gotify_msg.id);
                                                        if let Some(window) = app.get_webview_window("main") {
                                                            let _ = window.emit(
                                                                "verification-code-copied",
                                                                serde_json::json!({
                                                                    "code": code,
                                                                    "message_id": gotify_msg.id
                                                                }),
                                                            );
                                                        }
                                                    }
                                                    Err(e) => eprintln!("❌ 自动复制验证码失败: {}", e),
                                                }
                                            }
                                        }
                                    }
                                }
                                Ok(Some(Ok(Message::Ping(_)))) => {
                                    // 自动回复 pong（tokio-tungstenite 内部处理或此标记）
                                }
                                Ok(Some(Ok(Message::Pong(_)))) => {
                                    // 收到服务器 pong
                                }
                                Ok(Some(Ok(Message::Close(_)))) => {
                                    println!("⚠️ WebSocket 服务器主动关闭连接");
                                    break;
                                }
                                Ok(Some(Err(e))) => {
                                    eprintln!("⚠️ WebSocket 读取异常: {}", e);
                                    break;
                                }
                                Ok(None) => {
                                    println!("⚠️ WebSocket 数据流结束");
                                    break;
                                }
                                Err(_) => {
                                    eprintln!("⚠️ 45 秒内未收到响应或心跳，判定连接断开");
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            Err(e) => {
                eprintln!("❌ WebSocket 连接尝试失败: {}", e);
                let err_str = e.to_string();
                let friendly = if err_str.contains("os error 65") || err_str.contains("No route to host") {
                    "网络不可达，服务器无法连接".to_string()
                } else if err_str.contains("os error 61") || err_str.contains("Connection refused") {
                    "连接被拒绝，请检查服务器是否运行".to_string()
                } else if err_str.contains("os error 50") || err_str.contains("Network is down") {
                    "本机网络已断开".to_string()
                } else if err_str.contains("401") || err_str.contains("Unauthorized") {
                    "Token 认证失败，请检查客户端 Token".to_string()
                } else {
                    format!("连接失败: {}", e)
                };
                let _ = app.emit("websocket-error", &friendly);
            }
        }

        // 如果用户主动点击了停止连接，则跳出重连循环
        if !*ws_running.lock().unwrap() {
            break;
        }

        reconnect_attempt += 1;
        // 指数退避重连等待时间：2s, 4s, 8s, 16s, 最大 30s；唤醒/网络恢复可立即打断
        let delay_secs = std::cmp::min(1u64 << reconnect_attempt.min(5), 30);
        emit_status(&app, &ws_status, "reconnecting");
        println!("⏳ {} 秒后尝试重新连接...", delay_secs);
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs(delay_secs)) => {}
            _ = ws_retry_notify.notified() => {
                println!("⚡ 唤醒/网络恢复，立即重连");
                reconnect_attempt = 0;
            }
        }
    }

    emit_status(&app, &ws_status, "disconnected");
    let mut running = ws_running.lock().unwrap();
    *running = false;
    println!("🛑 WebSocket 异步运行任务已终止");

    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .manage(AppState {
            config: Arc::new(Mutex::new(load_config_from_file())),
            ws_running: Arc::new(Mutex::new(false)),
            ws_status: Arc::new(Mutex::new("connecting".to_string())),
            tray_icon: Arc::new(Mutex::new(None)),
            pin_menu_item: Arc::new(Mutex::new(None)),
            toggle_menu_item: Arc::new(Mutex::new(None)),
            dock_menu_item: Arc::new(Mutex::new(None)),
            is_suppressing_save: Arc::new(AtomicBool::new(true)),
            widget_move_debounce_token: Arc::new(AtomicU64::new(0)),
            widget_resize_debounce_token: Arc::new(AtomicU64::new(0)),
            display_change_seq: Arc::new(AtomicU64::new(0)),
            suppress_save_until_ms: Arc::new(AtomicU64::new(0)),
            stable_config_sig: Arc::new(Mutex::new(String::new())),
            last_move_event_ms: Arc::new(AtomicU64::new(0)),
            ws_retry_notify: Arc::new(tokio::sync::Notify::new()),
        })
        .setup(|app| {
            // macOS: 根据用户设置决定是否显示 Dock 图标
            #[cfg(target_os = "macos")]
            {
                let config_dir = get_config_dir();
                let dock_path = format!("{}/.gotify_show_in_dock.json", config_dir);
                let show_in_dock = std::fs::read_to_string(&dock_path)
                    .ok()
                    .and_then(|c| serde_json::from_str::<bool>(&c).ok())
                    .unwrap_or(false);

                let policy = if show_in_dock {
                    tauri::ActivationPolicy::Regular
                } else {
                    tauri::ActivationPolicy::Accessory
                };
                app.set_activation_policy(policy);
            }

            let app_handle = app.handle().clone();
            let main_window = app.get_webview_window("main").unwrap();

            #[cfg(target_os = "macos")]
            {
                if let Ok(ns_win_ptr) = main_window.ns_window() {
                    macos_window::schedule_enable_mouse_tracking(ns_win_ptr as *mut std::ffi::c_void);
                }
            }

            // 启动后台无焦鼠标移动监测任务：
            // macOS 对失焦/底层窗口不可靠地派发 mouseleave，WebKit 的 mouseleave 会丢失，
            // 导致"鼠标已离开但悬停状态卡住、磨砂不消退"。这里用 50ms 原生轮询可靠地
            // 同时驱动主小组件与应用盒：进入/移动 → inside=true，离开 → inside=false。
            // 主窗口同时依赖该事件实现无焦滑过标记已阅。
            let hover_app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let mut last_client_pos: [Option<(i32, i32)>; 2] = [None, None];
                loop {
                    // 显示屏睡眠时暂停轮询，避免无意义的定时唤醒
                    #[cfg(target_os = "macos")]
                    if macos_window::display_is_asleep() {
                        last_client_pos = [None, None];
                        let sleep_started = std::time::SystemTime::now();
                        tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
                        if sleep_started.elapsed().map(|d| d.as_secs() > 4).unwrap_or(false) {
                            request_ws_retry_if_needed(&hover_app);
                        }
                        continue;
                    }

                    let mut any_visible = false;
                    let mut any_inside = false;

                    for (i, label) in ["main", "app_shelf"].iter().enumerate() {
                        let Some(win) = hover_app.get_webview_window(label) else { continue };
                        if !win.is_visible().unwrap_or(false) {
                            last_client_pos[i] = None;
                            continue;
                        }
                        any_visible = true;

                        #[cfg(target_os = "macos")]
                        let loc: Option<(f64, f64)> = win
                            .ns_window()
                            .ok()
                            .and_then(|p| macos_window::get_window_client_mouse_location(p as *mut std::ffi::c_void));

                        #[cfg(target_os = "windows")]
                        let loc: Option<(f64, f64)> = win
                            .hwnd()
                            .ok()
                            .and_then(|h| windows_window::get_window_client_mouse_location(h.0 as isize, win.scale_factor().unwrap_or(1.0)));

                        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
                        let loc: Option<(f64, f64)> = None;

                        match loc {
                            Some((cx, cy)) => {
                                any_inside = true;
                                let rounded = (cx.round() as i32, cy.round() as i32);
                                if last_client_pos[i] != Some(rounded) {
                                    last_client_pos[i] = Some(rounded);
                                    // emit_to + JS 侧显式 target：仅发送给当前窗口，避免两个小组件互相联动
                                    let _ = win.emit_to(*label, "native-mouse-hover", serde_json::json!({ "x": cx, "y": cy, "inside": true }));
                                }
                            }
                            None => {
                                if last_client_pos[i].is_some() {
                                    last_client_pos[i] = None;
                                    let _ = win.emit_to(*label, "native-mouse-hover", serde_json::json!({ "x": -1.0, "y": -1.0, "inside": false }));
                                }
                            }
                        }
                    }

                    // 自适应轮询：光标在组件内 40ms；组件可见但未悬停 100ms；全部隐藏 500ms
                    let delay_ms = if !any_visible {
                        500
                    } else if any_inside {
                        40
                    } else {
                        100
                    };
                    let sleep_started = std::time::SystemTime::now();
                    tokio::time::sleep(tokio::time::Duration::from_millis(delay_ms)).await;
                    // 系统睡眠会让定时器显著超时；检测到时间跳变即视为唤醒并立即重连
                    let jumped = sleep_started.elapsed()
                        .map(|d| d.as_millis() > u128::from(delay_ms) + 3000)
                        .unwrap_or(false);
                    if jumped {
                        request_ws_retry_if_needed(&hover_app);
                    }
                }
            });

            // Windows: 根据用户设置决定是否在任务栏显示图标
            #[cfg(target_os = "windows")]
            {
                let config_dir = get_config_dir();
                let dock_path = format!("{}/.gotify_show_in_dock.json", config_dir);
                let show_in_dock = std::fs::read_to_string(&dock_path)
                    .ok()
                    .and_then(|c| serde_json::from_str::<bool>(&c).ok())
                    .unwrap_or(false);
                if !show_in_dock {
                    let _ = main_window.set_skip_taskbar(true);
                }
            }
            
            // 恢复桌面小组件位置与大小（按当前显示器组合取对应的布局）
            tauri::async_runtime::spawn(async move {
                let state: tauri::State<AppState> = app_handle.state();
                let always_on_top = get_window_always_on_top(app_handle.clone());

                let displays = displays_from_monitors(main_window.available_monitors().unwrap_or_default());
                let config_key = config_key_from_displays(&displays);
                extend_suppress_save(&state, 2000);
                if let Some(placement) = resolve_placement(WindowKind::Widget, &displays, &config_key, None) {
                    apply_placement(&main_window, WindowKind::Widget, &placement, &displays);
                    if !config_key.is_empty() {
                        if let Ok(mut sig) = state.stable_config_sig.lock() {
                            *sig = config_key.clone();
                        }
                    }
                } else {
                    // 极端兜底：拿不到显示器信息时沿用旧逻辑
                    let widget_config = load_widget_config_from_file();
                    let target_w = widget_config.widget_width.clamp(200, 800);
                    let target_h = widget_config.widget_height.clamp(140, 800);
                    let _ = main_window.set_size(tauri::Size::Logical(tauri::LogicalSize {
                        width: target_w as f64,
                        height: target_h as f64,
                    }));
                    let _ = main_window.center();
                }

                #[cfg(target_os = "macos")]
                {
                    if let Ok(ns_win_ptr) = main_window.ns_window() {
                        let ptr = ns_win_ptr as *mut std::ffi::c_void;
                        unsafe {
                            // 安装时由原生层直接读取持久化的风格/反光参数，避免用硬编码默认值覆盖用户设定
                            macos_install_liquid_glass(ptr, 26.0, 0.0);
                        }
                        if always_on_top {
                            let _ = main_window.set_always_on_top(true);
                            macos_window::schedule_set_floating(ptr, true);
                        } else {
                            let _ = main_window.set_always_on_top(false);
                            macos_window::schedule_set_desktop_pin(ptr, true);
                        }
                    }
                }

                #[cfg(target_os = "windows")]
                {
                    if let Ok(hwnd) = main_window.hwnd() {
                        windows_window::configure_widget_window(hwnd.0 as isize);
                        if always_on_top {
                            let _ = main_window.set_always_on_top(true);
                            windows_window::set_desktop_pin(hwnd.0 as isize, false);
                        } else {
                            let _ = main_window.set_always_on_top(false);
                            windows_window::set_desktop_pin(hwnd.0 as isize, true);
                        }
                    }
                }

                let _ = main_window.unminimize();
                let _ = main_window.show();
                let _ = main_window.set_focus();

                #[cfg(target_os = "windows")]
                {
                    if let Ok(hwnd) = main_window.hwnd() {
                        if always_on_top {
                            windows_window::set_desktop_pin(hwnd.0 as isize, false);
                        }
                    }
                }

                // 启动与初始布局完成后，延时解除事件抑制
                let suppress_flag = state.is_suppressing_save.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
                    suppress_flag.store(false, Ordering::SeqCst);
                    println!("🔓 小组件初始化就绪，已解除位置与尺寸保存抑制");
                });

                // 等待 1 秒后自动连接
                tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;

                let config = {
                    let cfg = state.config.lock().unwrap();
                    cfg.clone()
                };

                if let Some(config) = config {
                    println!("🚀 自动连接到 Gotify 服务器...");

                    let mut ws_running = state.ws_running.lock().unwrap();
                    if !*ws_running {
                        *ws_running = true;
                        drop(ws_running);

                        let ws_running_clone = state.ws_running.clone();
                        let ws_status_clone = state.ws_status.clone();
                        let ws_retry_clone = state.ws_retry_notify.clone();
                        tokio::spawn(async move {
                            if let Err(e) = run_websocket(app_handle, config, ws_running_clone, ws_status_clone, ws_retry_clone).await {
                                eprintln!("WebSocket error: {}", e);
                            }
                        });
                    }
                }
            });

            // 若应用盒此前处于开启状态，启动时自动恢复显示桌面应用盒
            let shelf_cfg = load_app_shelf_config_from_file();
            if shelf_cfg.is_open {
                let shelf_app = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
                    let _ = create_app_shelf_window(&shelf_app);
                });
            }

            // 监听显示器组合/分辨率变化：稳定后把各窗口恢复到该配置对应的位置
            start_display_watcher(app.handle().clone());

            // 创建系统托盘
            use tauri::{menu::{Menu, MenuItem}};

            println!("🔧 开始创建系统托盘...");
            let is_pinned = get_window_always_on_top(app.handle().clone());
            let initial_pin_text = if is_pinned {
                "🖥️ 常驻桌面 (底层)"
            } else {
                "📌 悬浮置顶 (前台)"
            };

            let show_in_dock = get_show_in_dock();
            let initial_dock_text = get_dock_menu_text(show_in_dock);

            let toggle_item = MenuItem::with_id(app, "toggle", "隐藏通知小组件", true, None::<&str>)?;
            let shelf_item = MenuItem::with_id(app, "shelf", "🗂️ 桌面应用盒", true, None::<&str>)?;
            let pin_item = MenuItem::with_id(app, "pin", initial_pin_text, true, None::<&str>)?;
            let dock_item = MenuItem::with_id(app, "dock", initial_dock_text, true, None::<&str>)?;
            let settings_item = MenuItem::with_id(app, "settings", "设置", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
            let tray_menu = Menu::with_items(app, &[&toggle_item, &shelf_item, &pin_item, &dock_item, &settings_item, &quit_item])?;

            // 保存菜单项到状态供实时双向同步
            let state: tauri::State<AppState> = app.state();
            *state.pin_menu_item.lock().unwrap() = Some(pin_item.clone());
            *state.toggle_menu_item.lock().unwrap() = Some(toggle_item.clone());
            *state.dock_menu_item.lock().unwrap() = Some(dock_item.clone());

            // 加载托盘图标 - macOS 使用单色 Template，Windows 使用彩色图标
            #[cfg(target_os = "macos")]
            let icon_png = include_bytes!("../icons/tray-icon.png");
            #[cfg(not(target_os = "macos"))]
            let icon_png = include_bytes!("../icons/32x32.png");

            let icon_image = image::load_from_memory(icon_png)
                .map_err(|e| format!("Failed to decode tray icon: {}", e))?;
            let (icon_width, icon_height) = icon_image.dimensions();
            let icon_rgba = icon_image.into_rgba8().into_raw();
            let icon = tauri::image::Image::new_owned(icon_rgba, icon_width, icon_height);
            println!("✅ 托盘图标加载成功");

            let is_macos = cfg!(target_os = "macos");

            let tray = TrayIconBuilder::new()
                .icon(icon)
                .icon_as_template(is_macos)
                .menu(&tray_menu)
                .show_menu_on_left_click(is_macos)
                .on_tray_icon_event(|tray, event| {
                    use tauri::tray::{TrayIconEvent, MouseButton, MouseButtonState};
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                        let app = tray.app_handle();
                        if let Some(window) = app.get_webview_window("main") {
                            let state: tauri::State<AppState> = app.state();
                            if window.is_visible().unwrap_or(false) && !window.is_minimized().unwrap_or(false) {
                                if window.is_focused().unwrap_or(false) {
                                    let _ = window.hide();
                                    if let Ok(guard) = state.toggle_menu_item.lock() {
                                        if let Some(ref item) = *guard {
                                            let _ = item.set_text("显示小组件");
                                        }
                                    }
                                } else {
                                    let _ = window.set_focus();
                                }
                            } else {
                                let _ = window.show();
                                let _ = window.unminimize();
                                let _ = window.set_focus();
                                if let Ok(guard) = state.toggle_menu_item.lock() {
                                    if let Some(ref item) = *guard {
                                        let _ = item.set_text("隐藏小组件");
                                    }
                                }
                            }
                        }
                    }
                })
                .on_menu_event(|app, event| {
                    match event.id.as_ref() {
                        "toggle" => {
                            if let Some(window) = app.get_webview_window("main") {
                                let state: tauri::State<AppState> = app.state();
                                if window.is_visible().unwrap_or(false) {
                                    let _ = window.hide();
                                    if let Ok(guard) = state.toggle_menu_item.lock() {
                                        if let Some(ref item) = *guard {
                                            let _ = item.set_text("显示小组件");
                                        }
                                    }
                                } else {
                                    let _ = window.show();
                                    let _ = window.unminimize();
                                    let _ = window.set_focus();
                                    if let Ok(guard) = state.toggle_menu_item.lock() {
                                        if let Some(ref item) = *guard {
                                            let _ = item.set_text("隐藏小组件");
                                        }
                                    }
                                }
                            }
                        }
                        "shelf" => {
                            let app_handle = app.clone();
                            tauri::async_runtime::spawn(async move {
                                let _ = toggle_app_shelf_window(app_handle).await;
                            });
                        }
                        "pin" => {
                            let _ = toggle_window_always_on_top(app.clone());
                        }
                        "dock" => {
                            let current = get_show_in_dock();
                            let _ = set_show_in_dock(app.clone(), !current);
                        }
                        "settings" => {
                            println!("🖱️ 用户点击了设置菜单");
                            let _ = app.emit("show-settings", ());
                        }
                        "quit" => {
                            println!("🚪 用户点击了退出菜单");
                            app.exit(0);
                        }
                        _ => {}
                    }
                })
                .build(app)?;
            println!("✅ 系统托盘创建成功");

            // 保存tray到状态
            let state: tauri::State<AppState> = app.state();
            let mut tray_icon = state.tray_icon.lock().unwrap();
            *tray_icon = Some(tray);

            Ok(())
        })
        .on_window_event(|window, event| match event {
            tauri::WindowEvent::CloseRequested { api, .. } => {
                // Windows & 主窗口：点击关闭或快捷键时，隐藏到托盘而不是直接退出应用
                if window.label() == "main" {
                    let _ = window.hide();
                    api.prevent_close();
                } else if window.label() == "app_shelf" {
                    // 允许销毁应用盒窗口，释放其 WebView 进程；设置项记录为关闭
                    update_shelf_config(|cfg| {
                        cfg.is_open = false;
                    });
                }
            }
            tauri::WindowEvent::Focused(focused) => {
                // 将真实的窗口焦点变化仅通知给对应窗口自身：
                // WKWebView 的 DOM focus/blur 事件在 App 激活时会在所有 webview 里乱触发，
                // 造成两个小组件互相联动变磨砂；这里用原生逐窗口焦点事件替代。
                let _ = window.emit_to(window.label(), "widget-focus", serde_json::json!({ "focused": focused }));
                if *focused {
                    // 睡眠唤醒或网络切换后用户一回到小组件，立即打断退避等待重连
                    request_ws_retry_if_needed(window.app_handle());
                    // 当桌面小组件被点击获得焦点时，临时提升层级到前台 (Level 3)，让用户能够看清并无阻碍操作
                    #[cfg(target_os = "macos")]
                    {
                        if let Ok(ns_win) = window.ns_window() {
                            macos_window::schedule_elevate_to_front(ns_win as *mut std::ffi::c_void);
                        }
                    }
                    #[cfg(target_os = "windows")]
                    {
                        if let Ok(hwnd) = window.hwnd() {
                            windows_window::bring_to_front(hwnd.0 as isize);
                        }
                    }
                } else {
                    // 小组件失去焦点时，若非悬浮置顶，则自动沉降回底层桌面，不遮挡正在操作的应用程序
                    let always_on_top = if window.label() == "main" {
                        get_window_always_on_top(window.app_handle().clone())
                    } else if window.label() == "app_shelf" {
                        load_app_shelf_config_from_file().always_on_top
                    } else {
                        false
                    };

                    if !always_on_top {
                        #[cfg(target_os = "macos")]
                        {
                            if let Ok(ns_win) = window.ns_window() {
                                macos_window::schedule_sink_to_desktop(ns_win as *mut std::ffi::c_void);
                            }
                        }

                        #[cfg(target_os = "windows")]
                        {
                            if let Ok(hwnd) = window.hwnd() {
                                windows_window::set_desktop_pin(hwnd.0 as isize, true);
                            }
                        }
                    }
                }
            }
            tauri::WindowEvent::Moved(_pos) => {
                let label = window.label().to_string();
                let kind = match label.as_str() {
                    "main" => WindowKind::Widget,
                    "app_shelf" => WindowKind::Shelf,
                    _ => return,
                };
                let state: tauri::State<AppState> = window.state();
                state.last_move_event_ms.store(now_ms(), Ordering::SeqCst);
                if state.is_suppressing_save.load(Ordering::SeqCst) {
                    return;
                }
                if now_ms() < state.suppress_save_until_ms.load(Ordering::SeqCst) {
                    return;
                }
                let app_handle = window.app_handle().clone();
                let Some(ww) = app_handle.get_webview_window(&label) else {
                    return;
                };
                let displays_at_event = displays_from_monitors(ww.available_monitors().unwrap_or_default());
                let sig_at_event = config_key_from_displays(&displays_at_event);
                if sig_at_event.is_empty() {
                    return;
                }
                // 只有「已稳定并完成布局恢复」的配置才允许写入：显示器切换瞬间 macOS 的
                // 搬迁/夹紧事件即使抢在轮询之前到达，也会被这里丢弃。
                let stable_now = state
                    .stable_config_sig
                    .lock()
                    .map(|s| s.clone())
                    .unwrap_or_default();
                if stable_now != sig_at_event {
                    return;
                }
                let seq_at_event = state.display_change_seq.load(Ordering::SeqCst);
                let token_arc = state.widget_move_debounce_token.clone();
                let current_token = token_arc.fetch_add(1, Ordering::SeqCst) + 1;
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(350)).await;
                    if token_arc.load(Ordering::SeqCst) != current_token {
                        return;
                    }
                    let state: tauri::State<AppState> = app_handle.state();
                    if state.is_suppressing_save.load(Ordering::SeqCst) {
                        return;
                    }
                    if now_ms() < state.suppress_save_until_ms.load(Ordering::SeqCst) {
                        return;
                    }
                    if state.display_change_seq.load(Ordering::SeqCst) != seq_at_event {
                        return;
                    }
                    let Some(ww) = app_handle.get_webview_window(&label) else {
                        return;
                    };
                    let displays = displays_from_monitors(ww.available_monitors().unwrap_or_default());
                    let sig_now = config_key_from_displays(&displays);
                    // 防抖期间显示器配置变了：这是 macOS 搬迁/夹紧窗口，不是用户摆放，直接丢弃
                    if sig_now.is_empty() || sig_now != sig_at_event {
                        return;
                    }
                    let stable_at_save = state
                        .stable_config_sig
                        .lock()
                        .map(|s| s.clone())
                        .unwrap_or_default();
                    if stable_at_save != sig_now {
                        return;
                    }
                    record_user_placement(&ww, kind, &displays, &sig_now);
                });
            }
            tauri::WindowEvent::Resized(size) => {
                let label = window.label().to_string();
                let kind = match label.as_str() {
                    "main" => WindowKind::Widget,
                    "app_shelf" => WindowKind::Shelf,
                    _ => return,
                };
                let state: tauri::State<AppState> = window.state();
                if state.is_suppressing_save.load(Ordering::SeqCst) {
                    return;
                }
                if now_ms() < state.suppress_save_until_ms.load(Ordering::SeqCst) {
                    return;
                }
                let factor = window.scale_factor().unwrap_or(1.0);
                let factor = if factor > 0.1 { factor } else { 1.0 };
                let logical_w = ((size.width as f64) / factor).round() as u32;
                let logical_h = ((size.height as f64) / factor).round() as u32;
                let valid = match kind {
                    WindowKind::Widget => {
                        logical_w >= 200 && logical_w <= 800 && logical_h >= 140 && logical_h <= 800
                    }
                    WindowKind::Shelf => logical_w >= 180 && logical_h >= 120,
                };
                if !valid {
                    return;
                }
                let app_handle = window.app_handle().clone();
                let Some(ww) = app_handle.get_webview_window(&label) else {
                    return;
                };
                let displays_at_event = displays_from_monitors(ww.available_monitors().unwrap_or_default());
                let sig_at_event = config_key_from_displays(&displays_at_event);
                if sig_at_event.is_empty() {
                    return;
                }
                let stable_now = state
                    .stable_config_sig
                    .lock()
                    .map(|s| s.clone())
                    .unwrap_or_default();
                if stable_now != sig_at_event {
                    return;
                }
                let seq_at_event = state.display_change_seq.load(Ordering::SeqCst);
                let token_arc = state.widget_resize_debounce_token.clone();
                let current_token = token_arc.fetch_add(1, Ordering::SeqCst) + 1;
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(350)).await;
                    if token_arc.load(Ordering::SeqCst) != current_token {
                        return;
                    }
                    let state: tauri::State<AppState> = app_handle.state();
                    if state.is_suppressing_save.load(Ordering::SeqCst) {
                        return;
                    }
                    if now_ms() < state.suppress_save_until_ms.load(Ordering::SeqCst) {
                        return;
                    }
                    if state.display_change_seq.load(Ordering::SeqCst) != seq_at_event {
                        return;
                    }
                    let Some(ww) = app_handle.get_webview_window(&label) else {
                        return;
                    };
                    let displays = displays_from_monitors(ww.available_monitors().unwrap_or_default());
                    let sig_now = config_key_from_displays(&displays);
                    if sig_now.is_empty() || sig_now != sig_at_event {
                        return;
                    }
                    let stable_at_save = state
                        .stable_config_sig
                        .lock()
                        .map(|s| s.clone())
                        .unwrap_or_default();
                    if stable_at_save != sig_now {
                        return;
                    }
                    // 缩放结束后位置可能也变了（从左上角/左侧拖拽缩放），一并按当前实际位置记录
                    record_user_placement(&ww, kind, &displays, &sig_now);
                });
            }
            tauri::WindowEvent::ThemeChanged(theme) => {
                println!("🎨 系统主题已更改: {:?}", theme);

                // 发送主题变化事件到前端
                let theme_str = match theme {
                    tauri::Theme::Light => "light",
                    tauri::Theme::Dark => "dark",
                    _ => "light", // 默认浅色主题
                };

                let _ = window.emit("tauri://theme-changed", serde_json::json!({
                    "theme": theme_str
                }));
            }
            tauri::WindowEvent::DragDrop(drag_event) => {
                if window.label() == "app_shelf" {
                    match drag_event {
                        tauri::DragDropEvent::Drop { paths, .. } => {
                            let str_paths: Vec<String> = paths.iter().map(|p| p.to_string_lossy().to_string()).collect();
                            if let Ok(updated) = add_apps_to_shelf(str_paths) {
                                let _ = window.emit("app-shelf-updated", updated);
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            save_config,
            save_config_to_file,
            get_config,
            test_connection,
            start_websocket,
            stop_websocket,
            is_websocket_running,
            get_connection_status,
            request_reconnect,
            open_external_url,
            show_settings_window,
            test_settings_window,
            get_system_theme,
            get_auto_launch,
            report_js_error,
            set_auto_launch,
            get_show_in_dock,
            set_show_in_dock,
            get_sound_config,
            save_sound_config,
            get_autocopy_config,
            save_autocopy_config,
            get_window_always_on_top,
            set_window_always_on_top,
            toggle_window_always_on_top,
            start_dragging_window,
            snap_window_to_edge,
            get_widget_config,
            save_widget_position,
            set_widget_size,
            set_widget_opacity,
            set_widget_mode_opacity,
            get_unread_effect,
            save_unread_effect,
            get_unread_bounce,
            save_unread_bounce,
            toggle_app_shelf_window,
            get_app_shelf_items,
            add_apps_to_shelf,
            remove_app_from_shelf,
            open_app_item,
            show_in_finder,
            pick_and_add_app,
            get_app_shelf_config,
            save_app_shelf_config,
            set_shelf_always_on_top,
            set_shelf_opacity,
            set_shelf_mode_opacity,
            activate_widget_window,
            deactivate_widget_window,
            set_app_shelf_hide_header,
            set_widget_glass,
            tune_widget_glass,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[tauri::command]
fn get_auto_launch() -> bool {
    #[cfg(target_os = "windows")]
    {
        use winreg::RegKey;
        use winreg::enums::*;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        if let Ok(key) = hkcu.open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Run") {
            if key.get_value::<String, _>("GotifyNotifier").is_ok() {
                return true;
            }
        }
    }

    let config_dir = get_config_dir();
    let path = format!("{}/.gotify_auto_launch.json", config_dir);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|c| serde_json::from_str::<bool>(&c).ok())
        .unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn escape_applescript_string(input: &str) -> String {
    input.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(target_os = "macos")]
fn escape_xml_text(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[tauri::command]
fn report_js_error(message: String) {
    eprintln!("🪲 [JS] {}", message);
}

#[tauri::command]
fn set_auto_launch(enabled: bool) -> Result<(), String> {
    let config_dir = get_config_dir();
    let path = format!("{}/.gotify_auto_launch.json", config_dir);
    std::fs::write(&path, serde_json::to_string_pretty(&enabled).unwrap())
        .map_err(|e| format!("保存开机启动设置失败: {}", e))?;

    #[cfg(target_os = "macos")]
    {
        let exe = std::env::current_exe().map_err(|e| format!("获取应用路径失败: {}", e))?;
        let bundle = exe
            .ancestors()
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("app"))
            .unwrap_or(&exe);

        let bundle_path = bundle.display().to_string();

        if enabled {
            // 通过 AppleScript 添加到登录项（显示在系统设置的登录项中）
            let script = format!(
                "tell application \"System Events\" to make login item at end with properties {{path:\"{}\", hidden:false}}",
                escape_applescript_string(&bundle_path)
            );
            let result = std::process::Command::new("osascript")
                .args(&["-e", &script])
                .output()
                .map_err(|e| format!("添加开机启动失败: {}", e))?;
            if !result.status.success() {
                let stderr = String::from_utf8_lossy(&result.stderr);
                eprintln!("⚠️ 添加登录项结果: {}", stderr);
            } else {
                println!("✅ 已添加登录项: {}", bundle_path);
            }

            // 额外创建 launchd plist 作为备份（部分 macOS 版本需要）
            let label = "com.gotify.notifier";
            let plist_path = format!(
                "{}/Library/LaunchAgents/{}.plist",
                std::env::var("HOME").unwrap_or_else(|_| ".".to_string()),
                label
            );
            let plist = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{}</string>
    <key>Program</key>
    <string>{}</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
</dict>
</plist>"#,
                label,
                escape_xml_text(&bundle_path)
            );
            let _ = std::fs::write(&plist_path, &plist);
        } else {
            // 从登录项移除
            let name = bundle
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let result = std::process::Command::new("osascript")
                .args(&["-e", &format!(
                    "tell application \"System Events\" to delete login item \"{}\"",
                    escape_applescript_string(&name)
                )])
                .output()
                .map_err(|e| format!("移除开机启动失败: {}", e))?;
            if !result.status.success() {
                let stderr = String::from_utf8_lossy(&result.stderr);
                println!("ℹ️ 删除登录项（可能不存在）: {}", stderr);
            } else {
                println!("✅ 已移除登录项: {}", name);
            }

            // 同时清理 launchd plist
            let label = "com.gotify.notifier";
            let plist_path = format!(
                "{}/Library/LaunchAgents/{}.plist",
                std::env::var("HOME").unwrap_or_else(|_| ".".to_string()),
                label
            );
            let _ = std::process::Command::new("launchctl")
                .args(&["unload", &plist_path])
                .output();
            let _ = std::fs::remove_file(&plist_path);
        }
    }

    #[cfg(target_os = "windows")]
    {
        use winreg::RegKey;
        use winreg::enums::*;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let key_path = r"Software\Microsoft\Windows\CurrentVersion\Run";
        let (key, _) = hkcu.create_subkey(key_path)
            .map_err(|e| format!("打开 Windows 注册表失败: {}", e))?;

        let app_name = "GotifyNotifier";
        if enabled {
            let exe = std::env::current_exe().map_err(|e| format!("获取当前程序路径失败: {}", e))?;
            let exe_str = exe.to_string_lossy().to_string();
            let cmd = format!("\"{}\"", exe_str);
            key.set_value(app_name, &cmd)
                .map_err(|e| format!("写入注册表开机启动失败: {}", e))?;
            println!("✅ 已写入 Windows 开机启动注册表: {}", cmd);
        } else {
            let _ = key.delete_value(app_name);
            println!("✅ 已从 Windows 开机启动注册表移除: {}", app_name);
        }
    }

    Ok(())
}

#[tauri::command]
fn get_show_in_dock() -> bool {
    let config_dir = get_config_dir();
    let path = format!("{}/.gotify_show_in_dock.json", config_dir);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|c| serde_json::from_str::<bool>(&c).ok())
        .unwrap_or(false)
}

#[tauri::command]
fn set_show_in_dock(app: tauri::AppHandle, enabled: bool) -> Result<(), String> {
    let config_dir = get_config_dir();
    let path = format!("{}/.gotify_show_in_dock.json", config_dir);
    std::fs::write(&path, serde_json::to_string_pretty(&enabled).unwrap())
        .map_err(|e| format!("保存任务栏/Dock 设置失败: {}", e))?;

    // 运行时切换 Dock 显示 (macOS)
    #[cfg(target_os = "macos")]
    {
        let policy = if enabled {
            tauri::ActivationPolicy::Regular
        } else {
            tauri::ActivationPolicy::Accessory
        };
        let _ = app.set_activation_policy(policy);
    }

    // 运行时切换任务栏图标显示 (Windows)
    #[cfg(target_os = "windows")]
    {
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.set_skip_taskbar(!enabled);
        }
    }

    // 实时更新托盘菜单快捷开关文字
    let state: tauri::State<AppState> = app.state();
    if let Ok(guard) = state.dock_menu_item.lock() {
        if let Some(ref item) = *guard {
            let text = get_dock_menu_text(enabled);
            let _ = item.set_text(text);
        }
    }

    // 广播事件通知前端设置页面同步刷新开关
    let _ = app.emit("tauri://show-in-dock-changed", serde_json::json!({ "enabled": enabled }));

    println!("🪟 任务栏/Dock 状态已更新: enabled={}", enabled);
    Ok(())
}

#[tauri::command]
fn get_window_always_on_top(app: tauri::AppHandle) -> bool {
    let config_dir = get_config_dir();
    let path = format!("{}/.gotify_always_on_top.json", config_dir);
    if let Ok(content) = std::fs::read_to_string(&path) {
        if let Ok(val) = serde_json::from_str::<bool>(&content) {
            return val;
        }
    }
    if let Some(window) = app.get_webview_window("main") {
        return window.is_always_on_top().unwrap_or(false);
    }
    false
}

#[tauri::command]
fn set_window_always_on_top(app: tauri::AppHandle, always_on_top: bool) -> Result<bool, String> {
    if let Some(window) = app.get_webview_window("main") {
        window.set_always_on_top(always_on_top).map_err(|e| format!("设置窗口置顶失败: {}", e))?;

        #[cfg(target_os = "macos")]
        {
            if let Ok(ns_win_ptr) = window.ns_window() {
                if always_on_top {
                    macos_window::schedule_set_floating(
                        ns_win_ptr as *mut std::ffi::c_void,
                        true,
                    );
                } else {
                    macos_window::schedule_set_desktop_pin(
                        ns_win_ptr as *mut std::ffi::c_void,
                        true,
                    );
                }
            }
        }

        #[cfg(target_os = "windows")]
        {
            if let Ok(hwnd) = window.hwnd() {
                if always_on_top {
                    windows_window::set_desktop_pin(hwnd.0 as isize, false);
                } else {
                    windows_window::set_desktop_pin(hwnd.0 as isize, true);
                }
            }
        }
    }
    let config_dir = get_config_dir();
    let path = format!("{}/.gotify_always_on_top.json", config_dir);
    let _ = std::fs::write(&path, serde_json::to_string_pretty(&always_on_top).unwrap());

    // 实时同步托盘菜单置顶状态项文本
    let state: tauri::State<AppState> = app.state();
    if let Ok(guard) = state.pin_menu_item.lock() {
        if let Some(ref item) = *guard {
            let text = if always_on_top {
                "🖥️ 常驻桌面 (底层)"
            } else {
                "📌 悬浮置顶 (前台)"
            };
            let _ = item.set_text(text);
        }
    }

    // 广播事件通知前端更新状态
    let _ = app.emit("tauri://always-on-top-changed", serde_json::json!({ "always_on_top": always_on_top }));

    println!("📌 窗口置顶/常驻桌面状态已设置: always_on_top={}", always_on_top);
    Ok(always_on_top)
}

#[tauri::command]
fn toggle_window_always_on_top(app: tauri::AppHandle) -> Result<bool, String> {
    let current = get_window_always_on_top(app.clone());
    let new_state = !current;
    set_window_always_on_top(app, new_state)
}

#[tauri::command]
fn start_dragging_window(window: tauri::WebviewWindow) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        if let Ok(ns_win) = window.ns_window() {
            macos_window::schedule_elevate_to_front(ns_win as *mut std::ffi::c_void);
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(hwnd) = window.hwnd() {
            windows_window::bring_to_front(hwnd.0 as isize);
        }
    }
    let _ = window.set_focus();

    let res = window.start_dragging().map_err(|e| format!("拖动窗口失败: {}", e));

    #[cfg(target_os = "macos")]
    {
        if let Ok(ns_win) = window.ns_window() {
            macos_window::schedule_elevate_to_front(ns_win as *mut std::ffi::c_void);
        }
    }
    let _ = window.set_focus();

    res
}

/// 前端交互状态机驱动的原生液态玻璃更新（macOS 26/27 NSGlassEffectView 多风格切换 + 光学折射调优）
#[tauri::command]
fn set_widget_glass(
    window: tauri::WebviewWindow,
    enabled: bool,
    opacity: Option<f64>,
    is_dark: Option<bool>,
    variant: Option<i32>,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        set_native_widget_glass(&window, enabled, opacity, is_dark, variant);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (window, enabled, opacity, is_dark, variant);
    }
    Ok(())
}

/// 实时微调原生液态玻璃光学参数（折射弧度、磨砂柔焦、高光棱镜强度、光弧纵深厚度）
#[tauri::command]
fn tune_widget_glass(
    window: tauri::WebviewWindow,
    refraction: Option<f64>,
    blur: Option<f64>,
    highlight: Option<f64>,
    arc_height: Option<f64>,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        if let Ok(ns_win_ptr) = window.ns_window() {
            let r = refraction.unwrap_or(0.0);
            let b = blur.unwrap_or(-1.0);
            let h = highlight.unwrap_or(-1.0);
            let a = arc_height.unwrap_or(0.0);
            unsafe {
                macos_tune_liquid_glass(ns_win_ptr as *mut std::ffi::c_void, r, b, h, a);
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (window, refraction, blur, highlight, arc_height);
    }
    Ok(())
}


#[tauri::command]
fn activate_widget_window(window: tauri::WebviewWindow) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        if let Ok(ns_win) = window.ns_window() {
            macos_window::schedule_elevate_to_front(ns_win as *mut std::ffi::c_void);
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(hwnd) = window.hwnd() {
            windows_window::bring_to_front(hwnd.0 as isize);
        }
    }
    // 不调用 set_focus：小组件窗口不成为 key 窗口，避免焦点态玻璃高光闪跳
    Ok(())
}

/// 空闲态主动沉降回桌面底层（替代原来依赖窗口失焦事件的沉底逻辑；
/// 小组件窗口不再成为 key 窗口后不会再收到 Focused(false) 事件）
#[tauri::command]
fn deactivate_widget_window(window: tauri::WebviewWindow) -> Result<(), String> {
    let always_on_top = if window.label() == "main" {
        get_window_always_on_top(window.app_handle().clone())
    } else if window.label() == "app_shelf" {
        load_app_shelf_config_from_file().always_on_top
    } else {
        false
    };

    if !always_on_top {
        #[cfg(target_os = "macos")]
        {
            if let Ok(ns_win) = window.ns_window() {
                macos_window::schedule_sink_to_desktop(ns_win as *mut std::ffi::c_void);
            }
        }
        #[cfg(target_os = "windows")]
        {
            if let Ok(hwnd) = window.hwnd() {
                windows_window::set_desktop_pin(hwnd.0 as isize, true);
            }
        }
    }
    Ok(())
}

#[tauri::command]
fn get_widget_config() -> WidgetConfig {
    load_widget_config_from_file()
}

#[tauri::command]
async fn save_widget_position(x: i32, y: i32) -> Result<(), String> {
    let mut config = load_widget_config_from_file();
    config.widget_x = Some(x);
    config.widget_y = Some(y);
    save_widget_config_to_file(&config)
}

#[tauri::command]
async fn set_widget_size(app: tauri::AppHandle, width: u32, height: u32) -> Result<WidgetConfig, String> {
    let w = width.clamp(200, 800);
    let h = height.clamp(140, 800);

    let window = app.get_webview_window("main")
        .ok_or_else(|| "找不到主窗口".to_string())?;

    {
        let state: tauri::State<AppState> = app.state();
        extend_suppress_save(&state, 1200);
    }

    window.set_size(tauri::Size::Logical(tauri::LogicalSize {
        width: w as f64,
        height: h as f64,
    })).map_err(|e| format!("设置尺寸失败: {}", e))?;

    let displays = displays_from_monitors(window.available_monitors().unwrap_or_default());
    let config_key = config_key_from_displays(&displays);
    if config_key.is_empty() {
        update_widget_config(|config| {
            config.widget_width = w;
            config.widget_height = h;
        });
    } else {
        record_user_size(WindowKind::Widget, &config_key, w, h);
    }

    Ok(load_widget_config_from_file())
}

#[tauri::command]
async fn set_widget_opacity(opacity: f64) -> Result<f64, String> {
    let clamped = opacity.clamp(0.05, 1.0);
    let mut config = load_widget_config_from_file();
    config.opacity = clamped;
    save_widget_config_to_file(&config)?;
    Ok(clamped)
}

#[tauri::command]
async fn set_widget_mode_opacity(mode: String, opacity: f64) -> Result<f64, String> {
    let clamped = opacity.clamp(0.05, 1.0);
    let mut config = load_widget_config_from_file();
    if mode == "floating" {
        config.floating_opacity = clamped;
    } else {
        config.desktop_opacity = clamped;
    }
    config.opacity = clamped;
    save_widget_config_to_file(&config)?;
    debug_log!("💾 已保存 {} 模式透明度: {:.2}", mode, clamped);
    Ok(clamped)
}

// ─────────────────────────────────────────────────────────────────────────────
// 桌面应用快捷收纳盒 (Desktop App Shelf)
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(target_os = "macos")]
extern "C" {
    fn macos_get_display_name(file_path: *const std::ffi::c_char) -> *mut std::ffi::c_char;
    fn macos_get_icon_png(file_path: *const std::ffi::c_char, target_size: i32, out_len: *mut i32) -> *mut u8;
    fn macos_pick_app_file() -> *mut std::ffi::c_char;
    fn macos_install_liquid_glass(ns_window_ptr: *mut std::ffi::c_void, corner_radius: f64, inset_pt: f64);
    fn macos_update_liquid_glass(ns_window_ptr: *mut std::ffi::c_void, active: i32, opacity: f64, is_dark: i32, variant_id: i32);
    fn macos_tune_liquid_glass(ns_window_ptr: *mut std::ffi::c_void, refraction: f64, blur: f64, highlight: f64, arc_height: f64);
    fn free(ptr: *mut std::ffi::c_void);
}

#[cfg(not(target_os = "macos"))]
#[allow(dead_code)]
unsafe fn macos_get_display_name(_file_path: *const std::ffi::c_char) -> *mut std::ffi::c_char { std::ptr::null_mut() }
#[cfg(not(target_os = "macos"))]
#[allow(dead_code)]
unsafe fn macos_get_icon_png(_file_path: *const std::ffi::c_char, _target_size: i32, _out_len: *mut i32) -> *mut u8 { std::ptr::null_mut() }
#[cfg(not(target_os = "macos"))]
#[allow(dead_code)]
unsafe fn macos_pick_app_file() -> *mut std::ffi::c_char { std::ptr::null_mut() }
#[cfg(not(target_os = "macos"))]
#[allow(dead_code)]
unsafe fn macos_install_liquid_glass(_ns_window_ptr: *mut std::ffi::c_void, _corner_radius: f64, _inset_pt: f64) {}
#[cfg(not(target_os = "macos"))]
#[allow(dead_code)]
unsafe fn macos_update_liquid_glass(_ns_window_ptr: *mut std::ffi::c_void, _active: i32, _opacity: f64, _is_dark: i32, _variant_id: i32) {}
#[cfg(not(target_os = "macos"))]
#[allow(dead_code)]
unsafe fn macos_tune_liquid_glass(_ns_window_ptr: *mut std::ffi::c_void, _refraction: f64, _blur: f64, _highlight: f64, _arc_height: f64) {}
#[cfg(not(target_os = "macos"))]
#[allow(dead_code)]
unsafe fn free(_ptr: *mut std::ffi::c_void) {}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct AppShelfItem {
    pub id: String,
    pub name: String,
    pub path: String,
    #[serde(default)]
    pub icon_path: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub icon_data: String,
    pub added_at: u64,
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct AppShelfConfig {
    pub window_x: Option<i32>,
    pub window_y: Option<i32>,
    pub window_width: u32,
    pub window_height: u32,
    pub opacity: f64,
    pub floating_opacity: f64,
    pub desktop_opacity: f64,
    pub always_on_top: bool,
    pub is_open: bool,
    #[serde(default)]
    pub hide_header: bool,
    /// 按「显示器组合 + 各屏逻辑分辨率」分别记住的位置/尺寸
    #[serde(default)]
    pub placements: HashMap<String, WindowPlacement>,
}

impl Default for AppShelfConfig {
    fn default() -> Self {
        AppShelfConfig {
            window_x: None,
            window_y: None,
            window_width: 320,
            window_height: 240,
            opacity: 0.35,
            floating_opacity: 0.92,
            desktop_opacity: 0.35,
            always_on_top: false,
            is_open: true,
            hide_header: false,
            placements: HashMap::new(),
        }
    }
}

fn shelf_icon_dir() -> std::path::PathBuf {
    std::path::PathBuf::from(get_config_dir()).join(".gotify_icons")
}

fn write_shelf_icon(id: &str, data_url: &str) -> Option<String> {
    use base64::Engine;
    let raw = data_url.split_once(',').map(|(_, b)| b).unwrap_or(data_url);
    let bytes = base64::prelude::BASE64_STANDARD.decode(raw).ok()?;
    if bytes.is_empty() { return None; }
    let dir = shelf_icon_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let file = dir.join(format!("{}.png", id));
    std::fs::write(&file, bytes).ok()?;
    Some(file.to_string_lossy().to_string())
}

fn load_app_shelf_items_from_file() -> Vec<AppShelfItem> {
    let config_dir = get_config_dir();
    let path = format!("{}/.gotify_app_shelf.json", config_dir);
    if let Ok(content) = std::fs::read_to_string(&path) {
        if let Ok(mut items) = serde_json::from_str::<Vec<AppShelfItem>>(&content) {
            // 一次性迁移：把历史 base64 图标落盘，后续只保存文件路径
            let mut migrated = false;
            for item in items.iter_mut() {
                if item.icon_path.is_none() && !item.icon_data.is_empty() {
                    if let Some(p) = write_shelf_icon(&item.id, &item.icon_data) {
                        item.icon_path = Some(p);
                        item.icon_data.clear();
                        migrated = true;
                    }
                }
            }
            if migrated {
                let _ = save_app_shelf_items_to_file(&items);
            }
            return items;
        }
    }
    Vec::new()
}

fn save_app_shelf_items_to_file(items: &[AppShelfItem]) -> Result<(), String> {
    let config_dir = get_config_dir();
    let path = format!("{}/.gotify_app_shelf.json", config_dir);
    let json = serde_json::to_string(items)
        .map_err(|e| format!("序列化应用盒失败: {}", e))?;
    std::fs::write(&path, json).map_err(|e| format!("写入应用盒配置失败: {}", e))
}

fn load_app_shelf_config_from_file() -> AppShelfConfig {
    let config_dir = get_config_dir();
    let path = format!("{}/.gotify_app_shelf_config.json", config_dir);
    if let Ok(content) = std::fs::read_to_string(&path) {
        if let Ok(cfg) = serde_json::from_str::<AppShelfConfig>(&content) {
            return cfg;
        }
    }
    AppShelfConfig::default()
}

fn save_app_shelf_config_to_file(config: &AppShelfConfig) -> Result<(), String> {
    let config_dir = get_config_dir();
    let path = format!("{}/.gotify_app_shelf_config.json", config_dir);
    let json = serde_json::to_string_pretty(config)
        .map_err(|e| format!("序列化应用盒窗口配置失败: {}", e))?;
    std::fs::write(&path, json).map_err(|e| format!("写入应用盒窗口配置失败: {}", e))
}

fn get_app_display_name(path: &str) -> String {
    #[cfg(target_os = "macos")]
    {
        if let Ok(c_path) = std::ffi::CString::new(path) {
            unsafe {
                let name_ptr = macos_get_display_name(c_path.as_ptr());
                if !name_ptr.is_null() {
                    let name = std::ffi::CStr::from_ptr(name_ptr).to_string_lossy().to_string();
                    free(name_ptr as *mut std::ffi::c_void);
                    if !name.trim().is_empty() {
                        return name;
                    }
                }
            }
        }
    }

    let p = std::path::Path::new(path);
    p.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(path)
        .to_string()
}

fn get_app_icon_data_url(path: &str) -> String {
    #[cfg(target_os = "macos")]
    {
        if let Ok(c_path) = std::ffi::CString::new(path) {
            let mut out_len: i32 = 0;
            unsafe {
                let png_ptr = macos_get_icon_png(c_path.as_ptr(), 128, &mut out_len);
                if !png_ptr.is_null() && out_len > 0 {
                    let slice = std::slice::from_raw_parts(png_ptr, out_len as usize);
                    use base64::Engine;
                    let b64 = base64::prelude::BASE64_STANDARD.encode(slice);
                    free(png_ptr as *mut std::ffi::c_void);
                    return format!("data:image/png;base64,{}", b64);
                }
            }
        }
    }

    String::new()
}

#[cfg(target_os = "macos")]
fn set_native_widget_glass(
    window: &tauri::WebviewWindow,
    enabled: bool,
    opacity: Option<f64>,
    is_dark: Option<bool>,
    variant: Option<i32>,
) {
    if let Ok(ns_win_ptr) = window.ns_window() {
        let fallback_op = if window.label() == "app_shelf" {
            load_app_shelf_config_from_file().opacity
        } else {
            load_widget_config_from_file().opacity
        };
        let op = opacity.unwrap_or(fallback_op).clamp(0.05, 1.0);
        let dark = is_dark.unwrap_or(false);
        let var_id = variant.unwrap_or(11);
        unsafe {
            macos_update_liquid_glass(
                ns_win_ptr as *mut std::ffi::c_void,
                if enabled { 1 } else { 0 },
                op,
                if dark { 1 } else { 0 },
                var_id,
            );
        }
    }
}

pub fn create_app_shelf_window(app: &tauri::AppHandle) -> Result<tauri::WebviewWindow, String> {
    if let Some(existing) = app.get_webview_window("app_shelf") {
        let _ = existing.show();
        let _ = existing.unminimize();
        let _ = existing.set_focus();
        return Ok(existing);
    }

    let cfg = load_app_shelf_config_from_file();
    let width = cfg.window_width.max(200) as f64;
    let height = cfg.window_height.max(140) as f64;

    // 窗口构建过程中的初始定位事件不写入持久化配置
    {
        let state: tauri::State<AppState> = app.state();
        extend_suppress_save(&state, 2500);
    }

    let win = tauri::WebviewWindowBuilder::new(
        app,
        "app_shelf",
        tauri::WebviewUrl::App("shelf.html".into()),
    )
    .title("桌面应用盒")
    .inner_size(width, height)
    .min_inner_size(200.0, 140.0)
    .resizable(true)
    .maximizable(false)
    .fullscreen(false)
    .decorations(false)
    .always_on_top(cfg.always_on_top)
    .transparent(true)
    .shadow(false)
    .build()
    .map_err(|e| format!("创建应用盒窗口失败: {}", e))?;
    debug_log!("🧱 shelf window created, initial rect={:?} displays={:?}", window_logical_rect(&win), displays_from_monitors(win.available_monitors().unwrap_or_default()));

    // 按当前显示器组合恢复应用盒的位置与尺寸
    let displays = displays_from_monitors(win.available_monitors().unwrap_or_default());
    let config_key = config_key_from_displays(&displays);
    if let Some(placement) = resolve_placement(WindowKind::Shelf, &displays, &config_key, None) {
        let applied = apply_placement(&win, WindowKind::Shelf, &placement, &displays);
        debug_log!("🧱 shelf apply from create: applied={} placement={:?}", applied, placement);
    } else {
        let _ = win.center();
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(ns_win_ptr) = win.ns_window() {
            let ptr = ns_win_ptr as *mut std::ffi::c_void;
            unsafe {
                // 安装时由原生层直接读取持久化的风格/反光参数
                macos_install_liquid_glass(ptr, 26.0, 0.0);
            }
            if cfg.always_on_top {
                macos_window::schedule_set_floating(ptr, true);
            } else {
                macos_window::schedule_set_desktop_pin(ptr, true);
            }
        }
    }

    Ok(win)
}

#[tauri::command]
async fn toggle_app_shelf_window(app: tauri::AppHandle) -> Result<bool, String> {
    if let Some(window) = app.get_webview_window("app_shelf") {
        if window.is_visible().unwrap_or(false) {
            // 关闭时销毁 WebView 释放内存，同时把位置/尺寸记到当前显示器组合的槽位里
            let displays = displays_from_monitors(window.available_monitors().unwrap_or_default());
            let config_key = config_key_from_displays(&displays);
            if !displays.is_empty() && !config_key.is_empty() {
                record_user_placement(&window, WindowKind::Shelf, &displays, &config_key);
            }
            update_shelf_config(|cfg| {
                cfg.is_open = false;
            });
            let _ = window.close();
            return Ok(false);
        } else {
            let _ = window.show();
            let _ = window.unminimize();
            let _ = window.set_focus();
            update_shelf_config(|cfg| {
                cfg.is_open = true;
            });
            return Ok(true);
        }
    }

    create_app_shelf_window(&app)?;
    update_shelf_config(|cfg| {
        cfg.is_open = true;
    });
    Ok(true)
}

#[tauri::command]
fn get_app_shelf_items() -> Result<Vec<AppShelfItem>, String> {
    Ok(load_app_shelf_items_from_file())
}

#[tauri::command]
fn add_apps_to_shelf(paths: Vec<String>) -> Result<Vec<AppShelfItem>, String> {
    let mut items = load_app_shelf_items_from_file();
    for raw_path in paths {
        let path = raw_path.trim().to_string();
        if path.is_empty() { continue; }
        let p = std::path::Path::new(&path);
        if !p.exists() { continue; }

        if items.iter().any(|it| it.path == path) {
            continue;
        }

        let name = get_app_display_name(&path);
        let icon_data = get_app_icon_data_url(&path);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let id = format!("{}_{}", now.as_millis(), items.len());
        let icon_path = write_shelf_icon(&id, &icon_data);
        // 已落盘则不再把 base64 写进配置，避免配置膨胀
        let icon_data = if icon_path.is_some() { String::new() } else { icon_data };

        items.push(AppShelfItem {
            id,
            name,
            path,
            icon_path,
            icon_data,
            added_at: now.as_secs(),
        });
    }

    save_app_shelf_items_to_file(&items)?;
    Ok(items)
}

#[tauri::command]
fn remove_app_from_shelf(id: String) -> Result<Vec<AppShelfItem>, String> {
    let mut items = load_app_shelf_items_from_file();
    if let Some(item) = items.iter().find(|it| it.id == id) {
        if let Some(icon) = item.icon_path.as_ref() {
            let _ = std::fs::remove_file(icon);
        }
    }
    items.retain(|it| it.id != id);
    save_app_shelf_items_to_file(&items)?;
    Ok(items)
}

#[tauri::command]
fn open_external_url(url: String) -> Result<(), String> {
    let parsed = url::Url::parse(url.trim()).map_err(|_| "链接格式无效".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https" | "mailto") {
        return Err(format!("不支持的链接协议: {}", parsed.scheme()));
    }
    let target = parsed.as_str();
    if target.chars().any(|c| c.is_control()) {
        return Err("链接包含非法字符".to_string());
    }

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(target)
            .spawn()
            .map_err(|e| format!("打开链接失败: {}", e))?;
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", target])
            .spawn()
            .map_err(|e| format!("打开链接失败: {}", e))?;
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        std::process::Command::new("xdg-open")
            .arg(target)
            .spawn()
            .map_err(|e| format!("打开链接失败: {}", e))?;
    }
    Ok(())
}

#[tauri::command]
fn open_app_item(path: String) -> Result<(), String> {
    let items = load_app_shelf_items_from_file();
    if !items.iter().any(|item| item.path == path) {
        return Err("该应用不在应用盒中".to_string());
    }

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&path)
            .spawn()
            .map_err(|e| format!("打开应用失败: {}", e))?;
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("cmd")
            .args(&["/C", "start", "", &path])
            .spawn()
            .map_err(|e| format!("打开应用失败: {}", e))?;
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        std::process::Command::new("xdg-open")
            .arg(&path)
            .spawn()
            .map_err(|e| format!("打开应用失败: {}", e))?;
    }
    Ok(())
}

#[tauri::command]
fn show_in_finder(path: String) -> Result<(), String> {
    let items = load_app_shelf_items_from_file();
    if !items.iter().any(|item| item.path == path) {
        return Err("该应用不在应用盒中".to_string());
    }

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .args(&["-R", &path])
            .spawn()
            .map_err(|e| format!("在访达中显示失败: {}", e))?;
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer")
            .args(&[format!("/select,{}", path)])
            .spawn()
            .map_err(|e| format!("在资源管理器中显示失败: {}", e))?;
    }
    Ok(())
}

#[tauri::command]
fn pick_and_add_app() -> Result<Vec<AppShelfItem>, String> {
    #[cfg(target_os = "macos")]
    {
        unsafe {
            let picked_ptr = macos_pick_app_file();
            if !picked_ptr.is_null() {
                let c_str = std::ffi::CStr::from_ptr(picked_ptr);
                let path = c_str.to_string_lossy().to_string();
                free(picked_ptr as *mut std::ffi::c_void);
                return add_apps_to_shelf(vec![path]);
            }
        }
    }
    Ok(load_app_shelf_items_from_file())
}

#[tauri::command]
fn get_app_shelf_config() -> Result<AppShelfConfig, String> {
    Ok(load_app_shelf_config_from_file())
}

#[tauri::command]
fn save_app_shelf_config(config: AppShelfConfig) -> Result<(), String> {
    save_app_shelf_config_to_file(&config)
}

#[tauri::command]
fn set_shelf_always_on_top(app: tauri::AppHandle, always_on_top: bool) -> Result<bool, String> {
    if let Some(window) = app.get_webview_window("app_shelf") {
        let _ = window.set_always_on_top(always_on_top);

        #[cfg(target_os = "macos")]
        {
            if let Ok(ns_win_ptr) = window.ns_window() {
                if always_on_top {
                    macos_window::schedule_set_floating(ns_win_ptr as *mut std::ffi::c_void, true);
                } else {
                    macos_window::schedule_set_desktop_pin(ns_win_ptr as *mut std::ffi::c_void, true);
                }
            }
        }

        let mut cfg = load_app_shelf_config_from_file();
        cfg.always_on_top = always_on_top;
        let _ = save_app_shelf_config_to_file(&cfg);
        return Ok(always_on_top);
    }
    Ok(always_on_top)
}

#[tauri::command]
async fn set_shelf_opacity(opacity: f64) -> Result<f64, String> {
    let clamped = opacity.clamp(0.05, 1.0);
    let mut config = load_app_shelf_config_from_file();
    config.opacity = clamped;
    save_app_shelf_config_to_file(&config)?;
    Ok(clamped)
}

#[tauri::command]
async fn set_shelf_mode_opacity(mode: String, opacity: f64) -> Result<f64, String> {
    let clamped = opacity.clamp(0.05, 1.0);
    let mut config = load_app_shelf_config_from_file();
    if mode == "floating" {
        config.floating_opacity = clamped;
    } else {
        config.desktop_opacity = clamped;
    }
    config.opacity = clamped;
    save_app_shelf_config_to_file(&config)?;
    Ok(clamped)
}

#[tauri::command]
fn set_app_shelf_hide_header(hide: bool) -> Result<bool, String> {
    let mut cfg = load_app_shelf_config_from_file();
    cfg.hide_header = hide;
    save_app_shelf_config_to_file(&cfg)?;
    Ok(hide)
}


#[cfg(test)]
mod verification_code_tests {
    use super::extract_verification_code;

    fn extract(title: &str, message: &str) -> Option<String> {
        extract_verification_code(title, message)
    }

    #[test]
    fn extracts_common_chinese_sms_codes() {
        assert_eq!(
            extract("短信", "【支付宝】验证码：483920，5分钟内有效。请勿泄露。"),
            Some("483920".to_string())
        );
        assert_eq!(
            extract("短信", "您的验证码是 123456，请勿向他人泄露。"),
            Some("123456".to_string())
        );
        assert_eq!(extract("登录", "【xx】您的登录校验码为 1234"), Some("1234".to_string()));
        assert_eq!(
            extract("验证码", "887766"),
            Some("887766".to_string())
        );
        assert_eq!(
            extract("短信", "验证码 123 456"),
            Some("123456".to_string())
        );
        assert_eq!(
            extract("短信", "验证码：１２３４５６"),
            Some("123456".to_string())
        );
    }

    #[test]
    fn extracts_english_codes() {
        assert_eq!(
            extract("SMS", "Your verification code is 654321."),
            Some("654321".to_string())
        );
        assert_eq!(extract("Login", "Your OTP: 778899"), Some("778899".to_string()));
        assert_eq!(
            extract("SMS", "123456 is your verification code"),
            Some("123456".to_string())
        );
        assert_eq!(
            extract("Security", "Your security code: 4321"),
            Some("4321".to_string())
        );
    }

    #[test]
    fn skips_non_code_numbers_near_keyword() {
        assert_eq!(
            extract("短信", "您尾号1234的账户登录验证码为567890，5分钟内有效"),
            Some("567890".to_string())
        );
        assert_eq!(
            extract("短信", "验证码通知：您尾号1234的账户发生一笔支出"),
            None
        );
        assert_eq!(extract("短信", "验证码已发送至13800138000"), None);
        assert_eq!(
            extract("短信", "验证码已过期，活动时间2026年，全场满1000减100"),
            None
        );
        assert_eq!(
            extract("短信", "验证码：123456，活动期间消费1000元可参与抽奖"),
            Some("123456".to_string())
        );
        assert_eq!(
            extract("短信", "客服电话400-123-4567，您的验证码是5678"),
            Some("5678".to_string())
        );
        assert_eq!(
            extract("短信", "您的验证码：1234.56"),
            None
        );
    }

    #[test]
    fn ignores_messages_without_verification_context() {
        assert_eq!(extract("群聊", "明天上午10点开会，地点3楼302"), None);
        assert_eq!(extract("促销", "Use code 123456 for 20% off"), None);
        assert_eq!(extract("验证码", "尚未生成，请稍后再试"), None);
        assert_eq!(
            extract("短信", "点击 https://example.com/verify?code=123456 完成验证"),
            None
        );
    }
}
