// forcewindowed - turn fullscreen / borderless windows back into normal
// resizable windowed windows. Works on a PID or a process name (all matching
// processes, e.g. the many CEF child processes of a single app).
//
// Self-elevating: if the target windows belong to a higher-integrity process
// (UIPI blocks SetWindowLong/SetWindowPos with ERROR_ACCESS_DENIED), the tool
// relaunches itself through the UAC "runas" verb and pipes its output back.

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::File;
use std::io::Write;
use std::mem::{size_of, zeroed};
use std::path::PathBuf;
use std::ptr::null_mut;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Security::*;
use windows_sys::Win32::System::Console::{GetConsoleTitleW, GetConsoleWindow, SetConsoleOutputCP};
use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::HiDpi::SetProcessDpiAwarenessContext;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const WS_OVERLAPPEDWINDOW_U: u32 = WS_OVERLAPPEDWINDOW;

// ---------------------------------------------------------------- helpers

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

fn quote_arg(a: &str) -> String {
    if !a.is_empty() && !a.contains([' ', '\t', '"']) {
        return a.to_string();
    }
    let mut s = String::from("\"");
    let mut bs = 0usize;
    for c in a.chars() {
        if c == '\\' {
            bs += 1;
        } else if c == '"' {
            for _ in 0..(bs * 2 + 1) {
                s.push('\\');
            }
            s.push('"');
            bs = 0;
        } else {
            for _ in 0..bs {
                s.push('\\');
            }
            bs = 0;
            s.push(c);
        }
    }
    for _ in 0..(bs * 2) {
        s.push('\\');
    }
    s.push('"');
    s
}

// ---------------------------------------------------------------- output

enum OutSink {
    Console,
    Buffer(Vec<String>),
    Log(File),
}

struct Out {
    sink: OutSink,
}

impl Out {
    fn console() -> Out {
        Out { sink: OutSink::Console }
    }
    fn buffer() -> Out {
        Out { sink: OutSink::Buffer(Vec::new()) }
    }
    fn log(f: File) -> Out {
        Out { sink: OutSink::Log(f) }
    }
    fn line(&mut self, s: &str) {
        match &mut self.sink {
            OutSink::Console => println!("{}", s),
            OutSink::Buffer(b) => b.push(s.to_string()),
            OutSink::Log(f) => {
                let _ = writeln!(f, "{}", s);
            }
        }
    }
    fn flush(&mut self) {
        if let OutSink::Buffer(b) = &mut self.sink {
            for l in b.iter() {
                println!("{}", l);
            }
            b.clear();
        }
    }
}

// ---------------------------------------------------------------- options

struct Options {
    targets: Vec<String>,
    size: Option<(i32, i32)>,
    percent: i32,
    list_only: bool,
    force: bool,
    watch_secs: u64,
    no_elevate: bool,
    interactive: bool,
    topmost: bool,
    no_topmost: bool,
}

fn print_help() {
    let lines = [
        "forcewindowed - force fullscreen/borderless windows into normal windows",
        "",
        "USAGE:",
        "    forcewindowed [OPTIONS] <PID | PROCESS_NAME>...",
        "",
        "ARGS:",
        "    <PID>             numeric process id",
        "    <PROCESS_NAME>    e.g. ETSShell or ETSShell.exe (matches every process with that name)",
        "",
        "OPTIONS:",
        "    -s, --size WxH    window outer size in pixels (default: --percent of the work area)",
        "    -p, --percent N   size as percent of the monitor work area (default 85)",
        "    -i, --interactive pick windows from a live list (default when no target)",
        "        --list        only list matching windows, do not touch them",
        "        --force       windowify even if the window does not look fullscreen/borderless",
        "        --watch N     keep watching for N seconds and re-apply if the app reverts",
        "        --no-elevate  do not self-elevate (may fail with access denied)",
        "        --topmost     pin this tool's own console window on top (default in -i mode)",
        "        --no-topmost  never pin this tool's own console window",
        "    -h, --help        show this help",
        "",
        "EXAMPLES:",
        "    forcewindowed ETSShell",
        "    forcewindowed ETSShell.exe --size 1280x800",
        "    forcewindowed 26292 --percent 80",
        "    forcewindowed ETSShell --list",
    ];
    println!("{}", lines.join("\n"));
}

fn parse_opts(args: &[String]) -> Result<Options, String> {
    let mut o = Options {
        targets: Vec::new(),
        size: None,
        percent: 85,
        list_only: false,
        force: false,
        watch_secs: 0,
        no_elevate: false,
        interactive: false,
        topmost: false,
        no_topmost: false,
    };
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-h" | "--help" => {
                print_help();
                std::process::exit(0);
            }
            "-i" | "--interactive" => o.interactive = true,
            "--list" => o.list_only = true,
            "--force" => o.force = true,
            "--no-elevate" => o.no_elevate = true,
            "--topmost" => o.topmost = true,
            "--no-topmost" => o.no_topmost = true,
            "-s" | "--size" => {
                i += 1;
                let v = args.get(i).ok_or("--size needs WxH")?;
                let (w, h) = v
                    .split_once(['x', 'X'])
                    .ok_or_else(|| format!("bad --size '{}', expected WxH", v))?;
                let w: i32 = w.parse().map_err(|_| format!("bad width '{}'", w))?;
                let h: i32 = h.parse().map_err(|_| format!("bad height '{}'", h))?;
                if w < 200 || h < 150 {
                    return Err(format!("size {}x{} too small", w, h));
                }
                o.size = Some((w, h));
            }
            "-p" | "--percent" => {
                i += 1;
                let v = args.get(i).ok_or("--percent needs a number")?;
                let p: i32 = v.parse().map_err(|_| format!("bad --percent '{}'", v))?;
                o.percent = p.clamp(20, 100);
            }
            "--watch" => {
                i += 1;
                let v = args.get(i).ok_or("--watch needs seconds")?;
                o.watch_secs = v.parse().map_err(|_| format!("bad --watch '{}'", v))?;
            }
            _ if a.starts_with("--") => return Err(format!("unknown option '{}'", a)),
            _ => o.targets.push(a.to_string()),
        }
        i += 1;
    }
    if o.targets.is_empty() && !o.list_only {
        // no target at all -> interactive picker
        o.interactive = true;
    }
    Ok(o)
}

// ---------------------------------------------------------------- elevation

fn is_elevated() -> bool {
    unsafe {
        let mut tok: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) == 0 {
            return false;
        }
        let mut elev: TOKEN_ELEVATION = zeroed();
        let mut ret: u32 = 0;
        let ok = GetTokenInformation(
            tok,
            TokenElevation,
            &mut elev as *mut _ as *mut c_void,
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret,
        );
        CloseHandle(tok);
        ok != 0 && elev.TokenIsElevated != 0
    }
}

/// Relaunch self through UAC. Returns the child exit code (or Err on failure).
fn relaunch_elevated(args: &[String], log_path: &std::path::Path) -> Result<i32, String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {}", e))?;
    let mut params: Vec<String> = args.iter().map(|a| quote_arg(a)).collect();
    params.push("--__child".to_string());
    params.push("--__log".to_string());
    params.push(quote_arg(&log_path.to_string_lossy()));
    let params_s = params.join(" ");

    let verb = wide("runas");
    let file = wide(&exe.to_string_lossy());
    let params_w = wide(&params_s);

    unsafe {
        let mut sei: SHELLEXECUTEINFOW = zeroed();
        sei.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        sei.fMask = SEE_MASK_NOCLOSEPROCESS;
        sei.lpVerb = verb.as_ptr();
        sei.lpFile = file.as_ptr();
        sei.lpParameters = params_w.as_ptr();
        sei.nShow = SW_HIDE;

        if ShellExecuteExW(&mut sei) == 0 {
            let err = GetLastError();
            return Err(match err {
                1223 => "elevation was cancelled by the user (UAC)".to_string(),
                _ => format!("ShellExecuteExW failed, error {}", err),
            });
        }
        if sei.hProcess.is_null() {
            return Err("elevated process handle missing".to_string());
        }
        WaitForSingleObject(sei.hProcess, u32::MAX);
        let mut code: u32 = 1;
        GetExitCodeProcess(sei.hProcess, &mut code);
        CloseHandle(sei.hProcess);
        Ok(code as i32)
    }
}

// ---------------------------------------------------------------- process lookup

fn snapshot_processes() -> Vec<(u32, String)> {
    let mut res = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return res;
        }
        let mut pe: PROCESSENTRY32W = zeroed();
        pe.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut pe) != 0 {
            loop {
                let name = from_wide(&pe.szExeFile);
                res.push((pe.th32ProcessID, name));
                if Process32NextW(snap, &mut pe) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    res
}

fn resolve_pids(targets: &[String], out: &mut Out) -> Vec<u32> {
    let mut pids: Vec<u32> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    for t in targets {
        if let Ok(p) = t.parse::<u32>() {
            pids.push(p);
        } else {
            names.push(t.to_ascii_lowercase().trim_end_matches(".exe").to_string());
        }
    }

    if !names.is_empty() {
        let procs = snapshot_processes();
        for n in &names {
            let exact: Vec<(u32, String)> = procs
                .iter()
                .filter(|(_, pn)| {
                    pn.to_ascii_lowercase().trim_end_matches(".exe") == n.as_str()
                })
                .cloned()
                .collect();
            let mut hits = exact;
            if hits.is_empty() {
                // fallback: substring match, helps when the real name has
                // a prefix/suffix the user did not remember
                hits = procs
                    .iter()
                    .filter(|(_, pn)| pn.to_ascii_lowercase().contains(n.as_str()))
                    .cloned()
                    .collect();
                if !hits.is_empty() {
                    out.line(&format!(
                        "name '{}' had no exact match, using substring matches",
                        n
                    ));
                }
            }
            if hits.is_empty() {
                out.line(&format!("no process named '{}'", n));
            } else {
                let list: Vec<String> = hits
                    .iter()
                    .map(|(pid, pn)| format!("{}({})", pn, pid))
                    .collect();
                out.line(&format!("match '{}': {}", n, list.join(", ")));
                for (pid, _) in hits {
                    pids.push(pid);
                }
            }
        }
    }

    pids.sort_unstable();
    pids.dedup();
    pids
}

// ---------------------------------------------------------------- window probe

unsafe fn window_class(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
    if n <= 0 {
        String::new()
    } else {
        from_wide(&buf[..n as usize])
    }
}

unsafe fn window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
    if n <= 0 {
        String::new()
    } else {
        from_wide(&buf[..n as usize])
    }
}

unsafe fn window_rect(hwnd: HWND) -> RECT {
    let mut r: RECT = zeroed();
    GetWindowRect(hwnd, &mut r);
    r
}

unsafe fn monitor_rects(hwnd: HWND) -> (RECT, RECT) {
    let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    let mut mi: MONITORINFO = zeroed();
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    if !hmon.is_null() && GetMonitorInfoW(hmon, &mut mi) != 0 {
        (mi.rcMonitor, mi.rcWork)
    } else {
        let r = RECT {
            left: 0,
            top: 0,
            right: GetSystemMetrics(SM_CXSCREEN),
            bottom: GetSystemMetrics(SM_CYSCREEN),
        };
        (r, r)
    }
}

fn is_system_class(c: &str) -> bool {
    matches!(
        c,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "Windows.UI.Core.CoreWindow"
            | "SysShadow"
            | "ForegroundStaging"
            | "MultitaskingViewFrame"
            | "XamlExplorerHostIslandWindow"
            | "ApplicationFrameWindow"
            | "ThumbnailDeviceHelperWnd"
            | "TaskListThumbnailWnd"
            | "IME"
            | "MSCTFIME UI"
    ) || c.starts_with("ShadowWnd@")
}

// ---------------------------------------------------------------- core

#[derive(Clone)]
struct WinInfo {
    hwnd: HWND,
    pid: u32,
    class: String,
    title: String,
    style: u32,
    rect: RECT,
    fullscreenish: bool,
}

fn is_fullscreenish(hwnd: HWND, style: u32, rect: &RECT) -> bool {
    let w = rect.right - rect.left;
    let h = rect.bottom - rect.top;
    if w <= 0 || h <= 0 {
        return false;
    }
    let (mon, _work) = unsafe { monitor_rects(hwnd) };
    let mw = (mon.right - mon.left).max(1);
    let mh = (mon.bottom - mon.top).max(1);
    let covers = w as i64 * 100 >= mw as i64 * 97 && h as i64 * 100 >= mh as i64 * 97;
    let borderless =
        (style & WS_CAPTION) == 0 && (style & WS_THICKFRAME) == 0 && w > 100 && h > 100;
    covers || borderless
}

struct CollectCtx<'a> {
    pids: Option<&'a [u32]>,
    wins: &'a mut Vec<WinInfo>,
}

unsafe extern "system" fn collect_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam as *mut CollectCtx);

    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if let Some(p) = ctx.pids {
        if !p.contains(&pid) {
            return 1;
        }
    }
    if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
        return 1;
    }
    // only unowned top-level windows (skip modal dialogs / tooltips / shadows)
    if !GetWindow(hwnd, GW_OWNER).is_null() {
        return 1;
    }
    let class = window_class(hwnd);
    if is_system_class(&class) {
        return 1;
    }

    let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
    let rect = window_rect(hwnd);
    let w = rect.right - rect.left;
    let h = rect.bottom - rect.top;
    // skip 1x1 helper windows and tiny toolbars
    if w < 80 || h < 60 {
        return 1;
    }

    let fullscreenish = is_fullscreenish(hwnd, style, &rect);
    ctx.wins.push(WinInfo {
        hwnd,
        pid,
        class,
        title: window_title(hwnd),
        style,
        rect,
        fullscreenish,
    });
    1
}

fn collect_windows(pids: Option<&[u32]>) -> Vec<WinInfo> {
    let mut wins = Vec::new();
    let mut ctx = CollectCtx {
        pids,
        wins: &mut wins,
    };
    unsafe {
        EnumWindows(Some(collect_cb), &mut ctx as *mut _ as LPARAM);
    }
    wins
}

struct ApplyResult {
    ok: bool,
    denied: bool,
}

fn apply_to_window(w: &WinInfo, opts: &Options, out: &mut Out) -> ApplyResult {
    unsafe {
        let hwnd = w.hwnd;
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let rect = window_rect(hwnd);
        let w0 = rect.right - rect.left;
        let h0 = rect.bottom - rect.top;
        let (mon, work) = monitor_rects(hwnd);
        let mw = (mon.right - mon.left).max(1);
        let mh = (mon.bottom - mon.top).max(1);

        // ---- compute target geometry on the monitor work area
        let work_w = (work.right - work.left).max(200);
        let work_h = (work.bottom - work.top).max(200);
        let (mut tw, mut th) = match opts.size {
            Some(s) => s,
            None => {
                let p = opts.percent as i64;
                (
                    ((work_w as i64 * p) / 100).max(640) as i32,
                    ((work_h as i64 * p) / 100).max(480) as i32,
                )
            }
        };
        tw = tw.clamp(200, work_w);
        th = th.clamp(150, work_h);
        let tx = work.left + (work_w - tw) / 2;
        let ty = work.top + (work_h - th) / 2;

        // ---- restyle: drop WS_POPUP, add a real frame
        let new_style =
            ((style & !WS_POPUP) | WS_OVERLAPPEDWINDOW_U | WS_VISIBLE | WS_CLIPSIBLINGS) as i32;

        SetLastError(0);
        let prev = SetWindowLongW(hwnd, GWL_STYLE, new_style);
        if prev == 0 {
            let err = GetLastError();
            if err != 0 {
                out.line(&format!(
                    "  FAIL hwnd 0x{:X} pid {} class {}: SetWindowLongW error {} ({}); try running elevated",
                    hwnd as usize,
                    w.pid,
                    w.class,
                    err,
                    if err == 5 { "access denied / higher integrity target" } else { "win32" }
                ));
                return ApplyResult { ok: false, denied: err == 5 };
            }
        }

        ShowWindow(hwnd, SW_RESTORE);
        let ok = SetWindowPos(
            hwnd,
            null_mut(),
            tx,
            ty,
            tw,
            th,
            SWP_FRAMECHANGED | SWP_NOZORDER | SWP_SHOWWINDOW,
        );

        let style_now = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let rect_now = window_rect(hwnd);
        let nw = rect_now.right - rect_now.left;
        let nh = rect_now.bottom - rect_now.top;

        if ok == 0 {
            let err = GetLastError();
            out.line(&format!(
                "  FAIL hwnd 0x{:X} pid {} class {}: SetWindowPos error {}",
                hwnd as usize, w.pid, w.class, err
            ));
            return ApplyResult { ok: false, denied: err == 5 };
        }

        let _ = mw;
        let _ = mh;
        out.line(&format!(
            "  OK   hwnd 0x{:X}  pid {}  class {}  \"{}\"",
            hwnd as usize, w.pid, w.class, window_title(hwnd)
        ));
        out.line(&format!(
            "       style 0x{:08X} -> 0x{:08X}",
            style, style_now
        ));
        out.line(&format!(
            "       rect  {}x{}@({},{}) -> {}x{}@({},{})",
            w0, h0, rect.left, rect.top, nw, nh, rect_now.left, rect_now.top
        ));
        ApplyResult { ok: true, denied: false }
    }
}

struct SweepResult {
    matched: u32,
    changed: u32,
    denied: u32,
}

fn sweep(pids: &[u32], opts: &Options, out: &mut Out) -> SweepResult {
    let wins = collect_windows(Some(pids));
    let mut r = SweepResult {
        matched: 0,
        changed: 0,
        denied: 0,
    };
    for w in &wins {
        r.matched += 1;
        if opts.list_only {
            out.line(&format!(
                "  hwnd 0x{:X}  pid {}  class {}  \"{}\"",
                w.hwnd as usize, w.pid, w.class, w.title
            ));
            out.line(&format!(
                "    style 0x{:08X}  rect {}x{}@({},{})  fullscreen-ish={}",
                w.style,
                w.rect.right - w.rect.left,
                w.rect.bottom - w.rect.top,
                w.rect.left,
                w.rect.top,
                w.fullscreenish
            ));
            continue;
        }
        if !w.fullscreenish && !opts.force {
            out.line(&format!(
                "  skip hwnd 0x{:X} pid {} class {} (already a normal window; use --force to override)",
                w.hwnd as usize, w.pid, w.class
            ));
            continue;
        }
        let a = apply_to_window(w, opts, out);
        if a.ok {
            r.changed += 1;
        }
        if a.denied {
            r.denied += 1;
        }
    }
    r
}

// ---------------------------------------------------------------- elevation (detached, for -i)

fn relaunch_elevated_detached(args: &[String]) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {}", e))?;
    let params_s = args
        .iter()
        .map(|a| quote_arg(a))
        .collect::<Vec<_>>()
        .join(" ");

    let verb = wide("runas");
    let file = wide(&exe.to_string_lossy());
    let params_w = wide(&params_s);

    unsafe {
        let mut sei: SHELLEXECUTEINFOW = zeroed();
        sei.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        sei.fMask = SEE_MASK_NOCLOSEPROCESS;
        sei.lpVerb = verb.as_ptr();
        sei.lpFile = file.as_ptr();
        sei.lpParameters = params_w.as_ptr();
        sei.nShow = SW_SHOWNORMAL;

        if ShellExecuteExW(&mut sei) == 0 {
            let err = GetLastError();
            return Err(match err {
                1223 => "用户取消了 UAC 提权".to_string(),
                _ => format!("ShellExecuteExW failed, error {}", err),
            });
        }
        if !sei.hProcess.is_null() {
            CloseHandle(sei.hProcess);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- topmost self

/// Find the visible top-level window that hosts our console.
/// Classic conhost: GetConsoleWindow() is already it. Windows Terminal / ConPTY:
/// that handle is a "PseudoConsoleWindow" owned by the real terminal window, so
/// follow the owner chain (and GetAncestor as a fallback), then try to match the
/// console title against visible top-level windows.
unsafe fn own_console_window() -> Option<HWND> {
    let h = GetConsoleWindow();
    if !h.is_null() {
        let mut cur = h;
        for _ in 0..8 {
            if IsWindowVisible(cur) != 0 && GetWindow(cur, GW_OWNER).is_null() {
                return Some(cur);
            }
            let owner = GetWindow(cur, GW_OWNER);
            if !owner.is_null() && owner != cur {
                cur = owner;
                continue;
            }
            let root = GetAncestor(cur, GA_ROOT);
            if !root.is_null() && root != cur {
                cur = root;
                continue;
            }
            break;
        }
    }

    // title match fallback (Windows Terminal mirrors the console title)
    let mut tbuf = [0u16; 512];
    let tn = GetConsoleTitleW(tbuf.as_mut_ptr(), tbuf.len() as u32);
    if tn == 0 {
        return None;
    }
    let console_title = from_wide(&tbuf[..tn as usize]);
    if console_title.is_empty() {
        return None;
    }
    struct TCtx<'a> {
        title: &'a str,
        found: Option<HWND>,
    }
    unsafe extern "system" fn find_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam as *mut TCtx);
        if ctx.found.is_some() || IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
            return 1;
        }
        if GetWindow(hwnd, GW_OWNER).is_null() && window_title(hwnd) == ctx.title {
            ctx.found = Some(hwnd);
        }
        1
    }
    let mut ctx = TCtx {
        title: &console_title,
        found: None,
    };
    EnumWindows(Some(find_cb), &mut ctx as *mut _ as LPARAM);
    ctx.found
}

fn pin_own_console_topmost() -> Option<HWND> {
    unsafe {
        let h = own_console_window()?;
        let ok = SetWindowPos(
            h,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        // verify it really is topmost now
        let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
        if ok == 0 || (ex & WS_EX_TOPMOST) == 0 {
            None
        } else {
            Some(h)
        }
    }
}

// ---------------------------------------------------------------- interactive

fn trunc(s: &str, n: usize) -> String {
    let mut t = String::new();
    for (i, c) in s.chars().enumerate() {
        if i >= n {
            t.push('~');
            break;
        }
        t.push(c);
    }
    t
}

fn interactive_session(opts: &Options, args: &[String]) {
    let mut out = Out::console();
    out.line(&format!(
        "forcewindowed {}  interactive  (elevated: {})",
        env!("CARGO_PKG_VERSION"),
        is_elevated()
    ));

    if !opts.no_topmost {
        match pin_own_console_topmost() {
            Some(h) => unsafe {
                out.line(&format!(
                    "console window 0x{:X} class {} pinned topmost",
                    h as usize,
                    window_class(h)
                ))
            },
            None => out.line("note: could not locate this console's window to pin it topmost"),
        }
    }

    if !is_elevated() && !opts.no_elevate {
        print!("当前未提权，高权限进程的窗口会被拒绝访问。以管理员身份重启本工具？[Y/n] ");
        let _ = std::io::stdout().flush();
        let mut ans = String::new();
        if std::io::stdin().read_line(&mut ans).is_ok() {
            let a = ans.trim().to_ascii_lowercase();
            if a.is_empty() || a == "y" || a == "yes" {
                match relaunch_elevated_detached(args) {
                    Ok(()) => {
                        println!("已请求提权，请在新窗口中继续操作（此窗口可关闭）。");
                        std::process::exit(0);
                    }
                    Err(e) => println!("[elevate] {}，继续以当前权限运行。", e),
                }
            }
        }
    }

    loop {
        // re-assert topmost every round: a fullscreen target may have stolen it
        if !opts.no_topmost {
            let _ = pin_own_console_topmost();
        }
        let procs = snapshot_processes();
        let pmap: HashMap<u32, String> = procs.into_iter().collect();
        let mut wins = collect_windows(None);
        wins.sort_by_key(|w| (!w.fullscreenish, w.pid, w.hwnd as usize));

        println!();
        println!("  #   FLAG  {:>6}  {:<16} {:<11} {}", "PID", "PROCESS", "SIZE", "TITLE");
        println!("  {}", "-".repeat(84));
        if wins.is_empty() {
            println!("  (没有可操作的顶层窗口)");
        }
        for (i, w) in wins.iter().enumerate() {
            let proc = pmap
                .get(&w.pid)
                .cloned()
                .unwrap_or_else(|| "?".to_string());
            println!(
                "  {:<3} {:<4}  {:>6}  {:<16} {:<11} {}",
                i + 1,
                if w.fullscreenish { "FULL" } else { "-" },
                w.pid,
                trunc(&proc, 16),
                format!("{}x{}", w.rect.right - w.rect.left, w.rect.bottom - w.rect.top),
                trunc(&w.title, 40)
            );
        }

        print!(
            "\n输入编号(空格/逗号分隔) | a=全部全屏 | r=刷新 | q=退出 > "
        );
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let low = line.to_ascii_lowercase();
        if low == "q" || low == "quit" || low == "exit" {
            break;
        }
        if low == "r" || low == "refresh" {
            continue;
        }

        let mut pick: Vec<usize> = Vec::new();
        if low == "a" || low == "all" || low == "*" {
            for (i, w) in wins.iter().enumerate() {
                if w.fullscreenish {
                    pick.push(i);
                }
            }
            if pick.is_empty() {
                println!("当前没有全屏/无边框窗口。");
                continue;
            }
        } else {
            for tok in line.split(|c: char| c == ',' || c == '，' || c.is_whitespace()) {
                let tok = tok.trim();
                if tok.is_empty() {
                    continue;
                }
                match tok.parse::<usize>() {
                    Ok(n) if n >= 1 && n <= wins.len() => {
                        if !pick.contains(&(n - 1)) {
                            pick.push(n - 1);
                        }
                    }
                    Ok(n) => println!("编号 {} 超出范围 (1-{})", n, wins.len()),
                    Err(_) => println!("无法识别的输入 '{}'", tok),
                }
            }
        }
        if pick.is_empty() {
            continue;
        }

        let mut okc = 0u32;
        let mut denied = 0u32;
        for idx in pick {
            let w = &wins[idx];
            println!();
            println!(
                ">> #{} pid {} {} \"{}\"",
                idx + 1,
                w.pid,
                w.class,
                w.title
            );
            let r = apply_to_window(w, opts, &mut out);
            if r.ok {
                okc += 1;
            }
            if r.denied {
                denied += 1;
            }
        }
        println!();
        println!("完成: {} 个成功, {} 个被拒绝", okc, denied);
        if denied > 0 && !is_elevated() {
            println!("提示: 被拒绝的窗口属于更高权限进程，可重新运行并选择以管理员身份重启。");
        }
    }
    println!("bye");
}

// ---------------------------------------------------------------- main

fn main() {
    unsafe {
        let _ = SetConsoleOutputCP(65001);
        // per-monitor DPI aware so sizes are real pixels on scaled displays
        let _ = SetProcessDpiAwarenessContext(-4isize as _);
    }

    let raw: Vec<String> = std::env::args().skip(1).collect();

    // strip internal flags used by the elevated child
    let mut child_mode = false;
    let mut log_path: Option<PathBuf> = None;
    let mut args: Vec<String> = Vec::new();
    let mut i = 0;
    while i < raw.len() {
        match raw[i].as_str() {
            "--__child" => child_mode = true,
            "--__log" => {
                i += 1;
                if let Some(p) = raw.get(i) {
                    log_path = Some(PathBuf::from(p));
                }
            }
            _ => args.push(raw[i].clone()),
        }
        i += 1;
    }

    let opts = match parse_opts(&args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {}", e);
            eprintln!("try: forcewindowed --help");
            std::process::exit(2);
        }
    };

    if opts.interactive {
        interactive_session(&opts, &args);
        std::process::exit(0);
    }

    if opts.topmost && !opts.no_topmost {
        let _ = pin_own_console_topmost();
    }

    // Only elevated processes can touch windows of higher-integrity targets
    // (UIPI). Try normal mode first when possible and switch to a UAC-elevated
    // child only if we actually hit ERROR_ACCESS_DENIED.
    let may_need_elevation = !child_mode && !opts.no_elevate && !opts.list_only && !is_elevated();
    let mut out = if child_mode {
        match log_path.as_ref().and_then(|p| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
                .ok()
        }) {
            Some(f) => Out::log(f),
            None => Out::console(),
        }
    } else if may_need_elevation {
        Out::buffer()
    } else {
        Out::console()
    };

    out.line(&format!(
        "forcewindowed {}  (elevated: {})",
        env!("CARGO_PKG_VERSION"),
        is_elevated()
    ));

    let pids = resolve_pids(&opts.targets, &mut out);
    if pids.is_empty() {
        out.line("no matching processes; nothing to do");
        out.flush();
        std::process::exit(3);
    }
    out.line(&format!("target pids: {:?}", pids));

    let res = sweep(&pids, &opts, &mut out);
    let matched = res.matched;
    let mut changed = res.changed;
    let mut denied = res.denied;

    if !opts.list_only && opts.watch_secs > 0 {
        let deadline = Instant::now() + Duration::from_secs(opts.watch_secs);
        out.line(&format!("watching for {}s ...", opts.watch_secs));
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(250));
            let r = sweep(&pids, &opts, &mut out);
            changed += r.changed;
            denied += r.denied;
        }
    }

    if opts.list_only {
        out.flush();
        if matched == 0 {
            out.line("no top-level windows found for those pids");
            std::process::exit(3);
        }
        std::process::exit(0);
    }

    out.line(&format!(
        "result: {} window(s) matched, {} force-windowed",
        matched, changed
    ));

    if may_need_elevation && denied > 0 {
        // discard the unprivileged attempt and redo everything elevated
        let tmp = std::env::temp_dir().join(format!("forcewindowed-{}.log", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        match relaunch_elevated(&args, &tmp) {
            Ok(code) => {
                if let Ok(s) = std::fs::read_to_string(&tmp) {
                    print!("{}", s);
                }
                let _ = std::fs::remove_file(&tmp);
                std::process::exit(code);
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                out.flush();
                eprintln!("[elevate] {}", e);
                std::process::exit(1223);
            }
        }
    }

    out.flush();
    if matched == 0 {
        // no matching process or no top-level window
        std::process::exit(3);
    }
    if denied > 0 {
        // at least one window could not be modified
        std::process::exit(1);
    }
    std::process::exit(0);
}
