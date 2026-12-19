# forcewindowed

把**全屏 / 无边框**窗口强制还原成普通可拖动、可缩放的窗口。输入 PID 或进程名即可，
自动处理同名多进程（例如 CEF 应用会开一堆 `ETSShell.exe`，只有其中一个拥有真正的主窗口）。

自带提权：当目标窗口属于更高完整性级别的进程（UIPI 会以 `ERROR_ACCESS_DENIED(5)` 拒绝
`SetWindowLong` / `SetWindowPos`）时，程序会自动通过 UAC `runas` 重新启动自己，
把子进程输出经临时日志回传到原终端，所以屏幕上只会看到一份完整结果。

## 构建

```bash
cargo build --release
# 产物: target/release/forcewindowed.exe
```

只用 `windows-sys` 一个依赖（Win32 FFI），编译产物约 170 KB。

## 用法

```
forcewindowed [OPTIONS] <PID | PROCESS_NAME>...

ARGS:
    <PID>             进程号
    <PROCESS_NAME>    进程名，如 ETSShell 或 ETSShell.exe（大小写不敏感，
                      会匹配该名字的所有进程；精确匹配不到时退化为子串匹配）

OPTIONS:
    -s, --size WxH    指定窗口外框尺寸（像素）
    -p, --percent N   按显示器工作区百分比取尺寸，默认 85（最小 640x480）
    -i, --interactive 交互模式：实时列出所有可见顶层窗口，挑编号处理（不带任何参数时默认进入）
        --list        只列出匹配到的窗口，不做修改
        --force       即使窗口看起来已经是普通窗口也强制改一遍
        --watch N     持续监控 N 秒，窗口若被应用改回全屏就再次还原
        --no-elevate  不自动提权（用于排查单窗口错误码）
        --topmost     把自己的控制台窗口强制置顶（交互模式默认开启）
        --no-topmost  不置顶自己的控制台窗口
    -h, --help        帮助
```

示例：

```bash
forcewindowed ETSShell                 # 按进程名，命中所有 ETSShell.exe 的主窗口
forcewindowed ETSShell.exe --size 1280x800
forcewindowed 26292 --percent 80       # 按 PID
forcewindowed ETSShell --list          # 先看看会动哪些窗口
forcewindowed ETSShell --watch 30      # 应用顽强重置全屏时用
forcewindowed                           # 不带参数 = 交互模式
forcewindowed -i                       # 同上，可再叠加 --percent / --size
```

## 交互模式

`forcewindowed`（不带参数）或 `forcewindowed -i` 进入交互选择，实时枚举所有可见顶层窗口：

```
  #   FLAG     PID  PROCESS          SIZE        TITLE
  ------------------------------------------------------------------------------------
  1   FULL   29116  powershell.exe   2561x1440   fw-test-fullscreen
  2   -      24216  Weixin.exe       1162x838    微信
  3   -      27196  WindowsTerminal.~ 1752x936   π - EtsViewer

输入编号(空格/逗号分隔) | a=全部全屏 | r=刷新 | q=退出 >
```

- `FULL` = 命中全屏/无边框判定（排序时排在最前），`-` = 普通窗口
- 输入 `1`、`1 3`、`1,3` 处理指定窗口；`a` 处理当前所有 FULL 窗口
- `r` 重新枚举，`q` 退出；处理完会自动刷新列表，可连续操作
- 启动时未提权会问一句「以管理员身份重启本工具？[Y/n]」，默认 Y 会通过 UAC 在新窗口里打开提权后的交互会话；
  选 n 也能用，只是高权限进程的窗口会报 `被拒绝`，并提示原因
- 交互模式下指定编号即视为显式选择，不再要求窗口必须像全屏
- **自己的控制台窗口自动置顶**：交互模式启动时把宿主窗口设成 `HWND_TOPMOST`，并在每轮刷新时重新压一次，
  避免被目标全屏窗口盖住；设置后还会回读 `WS_EX_TOPMOST` 校验，失败会打印 note。
  Windows Terminal 下 `GetConsoleWindow()` 返回的是隐藏的 `PseudoConsoleWindow`，程序会沿 owner 链找到
  真正的 `CASCADIA_HOSTING_WINDOW_CLASS` 终端窗口再置顶（经典 conhost 直接命中），实在找不到才退回标题匹配。

## 安全过滤

自动跳过这些窗口，避免误伤系统壳和后台 helper：

- 不可见、最小化、有 owner 的窗口（对话框/提示框/阴影窗）、宽<80 或高<60 的 1x1 helper / 小工具条
- 类名：`Progman`、`WorkerW`、`Shell_TrayWnd`、`Shell_SecondaryTrayWnd`、`Windows.UI.Core.CoreWindow`、
  `SysShadow`、`ForegroundStaging`、`MultitaskingViewFrame`、`XamlExplorerHostIslandWindow`、`ApplicationFrameWindow`、
  `ThumbnailDeviceHelperWnd`、`TaskListThumbnailWnd`、`IME`、`MSCTFIME UI`，以及所有 `ShadowWnd@*`

输出示例：

```
forcewindowed 0.1.0  (elevated: true)
match 'etsshell': ETSShell.exe(26292), ETSShell.exe(26568), ...
target pids: [17236, 19876, 26292, ...]
  OK   hwnd 0x2B08C6  pid 26292  class SHELL  "讯飞E听说"
       style 0x14020000 -> 0x14CF0000
       rect  0,0 1707x960 -> 214,80 1280x800
result: 1 window(s) matched, 1 force-windowed
```

## 判定与处理逻辑

对每个候选窗口：

1. `EnumWindows` 遍历顶层窗口，按 PID 过滤（PID 由 `PROCESS_NAME` 经
   `CreateToolhelp32Snapshot` 展开，所以同名多进程全部覆盖）。
2. 过滤掉不可见、最小化、有 owner 的窗口（对话框/提示框/阴影窗），
   以及 `Progman` / `WorkerW` / `Shell_TrayWnd` / `ShadowWnd@*` 等系统壳窗口。
3. 判定「全屏或类全屏」：
   - 窗口矩形覆盖所在显示器 ≥97% 宽且 ≥97% 高；或
   - 无 `WS_CAPTION` 且无 `WS_THICKFRAME` 的无边框窗口（kiosk 风格）。
4. 处理：`style = (style & ~WS_POPUP) | WS_OVERLAPPEDWINDOW | WS_VISIBLE | WS_CLIPSIBLINGS`，
   `ShowWindow(SW_RESTORE)`，再 `SetWindowPos(SWP_FRAMECHANGED|SWP_NOZORDER|SWP_SHOWWINDOW)`
   到工作区居中、按 `--size`/`--percent` 计算的位置尺寸。
5. 全程 per-monitor DPI aware，所以数值都是真实像素（150% 缩放的 2560x1440 屏上
   `--percent 60` 就是 1536x864，而不是 1024x576）。

## 提权流程

```
未提权运行
   └─ 先在普通权限下枚举并处理（输出暂存内存）
        ├─ 全部成功 → 直接打印，退出 0          （绝大多数普通窗口不需要提权）
        └─ 出现 ERROR_ACCESS_DENIED → 丢弃缓冲
             └─ ShellExecuteExW(verb="runas", SW_HIDE) 重新启动自己
                  └─ 子进程把结果写临时日志，父进程等它结束并打印日志
```

`--list` 只读，不提权；`--no-elevate` 可关闭自动提权。

## 退出码

| 码 | 含义 |
|----|------|
| 0 | 成功（含窗口本来就是普通窗口、无需改动） |
| 1 | 有窗口修改失败（权限/错误） |
| 2 | 参数错误 |
| 3 | 没找到匹配的进程或可见顶层窗口 |
| 1223 | 用户取消了 UAC 提权 |

## 测试

`test_form.ps1` 会弹出一个无边框全屏 WinForms 窗口当靶子：

```powershell
powershell -NoProfile -STA -File test_form.ps1          # 普通权限靶子
powershell -NoProfile -Command "Start-Process powershell -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-STA','-File','test_form.ps1'"   # 高完整性靶子，用来验证自动提权
forcewindowed <那个 powershell 的 pid> --percent 60
```

## 已知限制

- 只处理顶层窗口：CEF/Electron 等子窗口靠应用响应 `WM_SIZE` 自行重排（实测 CEF 会跟随）。
- 页面内部按固定像素排版的应用（例如 ETS 的 `WindowScale=150`）窗口化后内容可能被裁切，
  那是应用自身的缩放系数问题，不在本工具范围内。
- 系统级保护进程（如带 PPL 的）即使提权也无法改窗口样式。
