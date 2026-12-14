//! 合成器状态：所有 handler 共享的那一份数据。
//!
//! 结构与 Smithay 的 `smallvil` 示例同构，但窗口不直接进 `Space` 了事：
//! `Shell` 记层/tag/焦点，`Space` 只负责坐标、层叠与命中测试。

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use smithay::desktop::{PopupManager, Space, Window};
use smithay::input::keyboard::{KeyboardSource, KeymapFile, Layout, ModifiersState, XkbConfig};
use smithay::input::pointer::CursorImageStatus;
use smithay::input::{Seat, SeatState};
use smithay::output::Output;
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{EventLoop, Interest, LoopSignal, Mode, PostAction};
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Display, DisplayHandle};
use smithay::utils::{Logical, Point, Transform};
use smithay::wayland::compositor::{CompositorClientState, CompositorState};
use smithay::wayland::dmabuf::{DmabufGlobal, DmabufState};
use smithay::wayland::fractional_scale::FractionalScaleManagerState;
use smithay::wayland::input_method::InputMethodManagerState;
use smithay::wayland::output::OutputManagerState;
use smithay::wayland::presentation::PresentationState;
use smithay::wayland::selection::data_device::DataDeviceState;
use smithay::wayland::selection::primary_selection::PrimarySelectionState;
use smithay::wayland::selection::wlr_data_control::DataControlState;
use smithay::wayland::shell::wlr_layer::WlrLayerShellState;
use smithay::wayland::shell::xdg::XdgShellState;
use smithay::wayland::shell::xdg::decoration::XdgDecorationState;
use smithay::wayland::shm::ShmState;
use smithay::wayland::socket::ListeningSocketSource;
use smithay::wayland::text_input::TextInputManagerState;
use smithay::wayland::viewporter::ViewporterState;
use smithay::wayland::virtual_keyboard::VirtualKeyboardManagerState;
use smithay::wayland::xdg_activation::XdgActivationState;

#[cfg(feature = "xwayland")]
use smithay::{
    wayland::{
        xwayland_keyboard_grab::XWaylandKeyboardGrabState, xwayland_shell::XWaylandShellState,
    },
    xwayland::X11Wm,
};

use crate::config::Config;
use crate::input::Binds;
use crate::ipc::IpcServer;
use crate::layout::{Fraction, Rect};
use crate::notify::{self, NotifyHandle, Snapshot};
use crate::runner::Runner;
use crate::shell::{Shell, WindowId};
use crate::systray::{Snapshot as TraySnapshot, TrayHandle};
use crate::ui::bar::Bar;
use crate::ui::cursor::PointerElement;
use crate::ui::icon::Icon;
use crate::ui::paint::Fonts;
use crate::ui::tray::TrayPopup;

/// `CLOCK_MONOTONIC`，presentation-time 的时间基准。
const CLOCK_MONOTONIC: u32 = 1;

/// 服务端选区的来源标记。
///
/// 合成器自己当选区持有者只发生在一种情况：X11 程序拥有选区，需要把它
/// 以服务端选区的形式发布给 Wayland 客户端。Wayland 客户端读这个选区时，
/// `SelectionHandler::send_selection` 再去 X server 拉数据。
#[derive(Clone, Copy, Debug)]
pub struct X11Selection;

/// 当前生效的虚拟键盘 keymap，以及换上它之前保存的键盘状态。
///
/// 为什么需要它：`zwp_virtual_keyboard_v1` 的键码要按客户端自己的 keymap 解释，
/// 而 wtype 之类的注入工具每次运行都会生成一份只含所需键的极简 keymap；把这份
/// keymap 永久装到 seat 上会让物理键盘的 Super 直接变成 NoSymbol，所有
/// `Mod+...` 绑定失效。所以只在这台虚拟键盘自己发事件期间临时换上，
/// 物理键一按下就换回配置 keymap（与 niri 的做法一致）。
/// 详见 [`State::activate_virtual_keyboard_keymap`]。
pub struct VirtualKeyboardKeymap {
    /// 哪台虚拟键盘提供的 keymap；`KeyboardSource` 唯一标识一个虚拟键盘。
    pub source: KeyboardSource,
    pub keymap: KeymapFile,
    /// 换 keymap 会重置布局与锁定状态，换回来时要恢复。
    pub saved: SavedKeyboardState,
}

/// 换 keymap 会丢掉的那部分键盘状态。
#[derive(Debug, Clone, Copy, Default)]
pub struct SavedKeyboardState {
    pub layout: Option<Layout>,
    pub caps_lock: Option<bool>,
    pub num_lock: Option<bool>,
}

/// 合成器全局状态。
pub struct State {
    pub start_time: Instant,
    /// 本进程创建的 Wayland 套接字名；子进程通过 `WAYLAND_DISPLAY` 连上来。
    pub socket_name: OsString,
    pub display_handle: DisplayHandle,
    pub loop_signal: LoopSignal,

    pub config: Config,
    pub config_path: PathBuf,
    pub binds: Binds,
    /// 自绘界面（bar / 标题条 / 托盘菜单）共享的字体栈。
    pub fonts: Arc<Mutex<Fonts>>,

    /// 控制套接字；启动失败时为 `None`，合成器照常工作（ADR 0007）。
    pub ipc: Option<IpcServer>,

    /// 坐标系、层叠与命中测试的唯一真相。
    pub space: Space<Window>,
    /// 层、tag 与焦点顺序。
    pub shell: Shell,
    /// 当前获得键盘/动作焦点的输出；指针在哪个输出上就切到哪个。
    pub output: Option<Output>,
    /// 所有输出，按连接顺序；`output` 是它的一个成员。
    pub outputs: Vec<Output>,
    /// 每个输出自己的 bar；工作区由它预留。
    pub bars: HashMap<String, Bar>,
    /// 每个输出扣掉 bar / layer 独占区后的工作区（逻辑坐标）。
    pub work_areas: HashMap<String, Rect>,
    /// bar 右侧的状态文本（基线从 stdin 读，见 `init_status_reader`）。
    ///
    /// 用 `Arc<str>` 是因为每帧组装 `BarView` 时都会拷贝一次；文本没变时
    /// 只应拷贝指针，而不是整行字符串。
    pub status_text: Arc<str>,
    /// `org.freedesktop.Notifications` 的控制句柄；没接管时为 `None`。
    pub notify: Option<NotifyHandle>,
    /// 通知服务推来的最新快照。
    pub notify_snapshot: Snapshot,
    /// 正在浏览的历史条目 id；`None` 表示看实时通知。
    pub notify_view: Option<u32>,
    /// 最近一次浏览输入的时刻（浏览会超时退出）。
    pub notify_view_at: u64,
    /// 当前显示的通知正文滚动了多少字节。
    pub notify_offset: usize,
    /// 通知动作选择器选中的动作序号。
    pub notify_pick: Option<usize>,
    /// 选择器属于哪条通知。
    pub notify_pick_id: Option<u32>,
    /// 当前正在显示的条目 id；变化时重置滚动偏移。
    pub(crate) notify_shown: Option<u32>,
    /// 通知区滚轮的累积量（基线一个刻度 15）。
    pub(crate) notify_wheel: f64,
    /// `org.kde.StatusNotifierWatcher` 的控制句柄；没接管时为 `None`。
    pub tray: Option<TrayHandle>,
    /// 托盘服务推来的最新快照。
    pub tray_snapshot: TraySnapshot,
    /// 托盘右键菜单的浮层。
    pub tray_popup: TrayPopup,
    /// 命令提示的完整状态（基线 `runner_active` 等一组全局变量）。
    pub runner: Runner,
    /// 窗口模式候选对应的窗口 id，与传给 runner 的标签一一对应。
    pub(crate) runner_windows: Vec<WindowId>,
    /// runner 候选图标的缓存（图标名 → 图标，`None` 表示查过但没有）。
    pub(crate) runner_icon_cache: HashMap<String, Option<Arc<Icon>>>,
    /// 状态行滚轮命令的累积量（基线一个鼠标刻度是 15）。
    pub(crate) status_scroll: f64,
    /// 扣掉 bar 与 layer-shell 独占区之后的工作区。
    pub work_area: Rect,
    /// 新浮动窗口的级联偏移步数。
    pub cascade: i32,

    /// 指针位置，供拖动 grab 与命中测试使用。
    pub pointer_location: Point<f64, Logical>,
    /// 最近一次键盘事件的修饰键状态（拖动判定要用）。
    pub keyboard_modifiers: ModifiersState,
    pub cursor_status: CursorImageStatus,
    /// 光标主题与渲染元素（命名光标 + 客户端自绘光标）。
    pub pointer_element: PointerElement,
    /// layer-shell 的独占键盘焦点；有值时窗口焦点不许抢键盘。
    pub layer_keyboard_focus: Option<WlSurface>,
    /// 虚拟键盘临时换上的 keymap；`None` 表示 seat 上就是配置 keymap。
    pub virtual_keyboard_keymap: Option<VirtualKeyboardKeymap>,
    /// 配置 keymap 的文本快照，避免每次换回来都重新编译。
    pub(crate) configured_keymap: Option<KeymapFile>,

    /// 画面是否有未画出来的变化。winit 后端在事件循环空闲时据此决定要不要出帧，
    /// 没有变化就彻底不画——空闲桌面不该持续占用 GPU。
    pub needs_redraw: bool,
    /// 每次请求重绘都自增。udev 后端用它判断某块输出是否已经画过最新状态，
    /// 避免同一轮里给同一个 CRTC 排多次重绘定时器。
    pub redraw_serial: u64,
    /// 显示器是否处于点亮状态；关闭时 udev 后端让 CRTC 进入 DPMS off，
    /// 并且不再提交新帧。输入层会自动把它改回 `true`。
    pub monitors_active: bool,

    /// winit 后端的渲染器与 damage 跟踪器；dmabuf 导入要直接拿到渲染器。
    #[cfg(feature = "winit")]
    pub winit_data: Option<crate::backend::winit::WinitData>,
    /// udev 后端的渲染器、DRM 输出与输入会话。
    #[cfg(feature = "udev")]
    pub udev_data: Option<crate::backend::udev::UdevData>,

    // Smithay 协议状态
    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub shm_state: ShmState,
    pub output_manager_state: OutputManagerState,
    pub seat_state: SeatState<Self>,
    pub data_device_state: DataDeviceState,
    pub primary_selection_state: PrimarySelectionState,
    /// wlr-data-control：剪贴板管理器（wl-paste --watch、clipvault 等）靠它读取选区变化。
    pub data_control_state: DataControlState,
    pub popups: PopupManager,
    pub seat: Seat<Self>,
    pub xdg_decoration_state: XdgDecorationState,
    pub xdg_activation_state: XdgActivationState,
    pub layer_shell_state: WlrLayerShellState,
    pub viewporter_state: ViewporterState,
    pub presentation_state: PresentationState,
    pub dmabuf_state: DmabufState,
    /// 注册成功的 dmabuf global；后端没有渲染器时为 `None`。
    pub dmabuf_global: Option<DmabufGlobal>,
    /// wp_fractional_scale_manager_v1；分数缩放客户端据此拿 preferred_scale。
    pub fractional_scale_state: FractionalScaleManagerState,

    /// xwayland-shell 协议；X11 窗口靠它把 X11 surface 和 wl_surface 关联起来。
    #[cfg(feature = "xwayland")]
    pub xwayland_shell_state: XWaylandShellState,
    /// X11 客户端申请键盘 grab 时用。
    #[cfg(feature = "xwayland")]
    pub xwayland_keyboard_grab_state: XWaylandKeyboardGrabState,
    /// 运行中的 X11 window manager；XWayland 就绪后才有值。
    #[cfg(feature = "xwayland")]
    pub xwm: Option<X11Wm>,
    /// XWayland 的 display number（`DISPLAY=:N`）。
    #[cfg(feature = "xwayland")]
    pub xdisplay: Option<u32>,
    /// 不受管理的 override-redirect 窗口（菜单、tooltip、DND 图标）。
    #[cfg(feature = "xwayland")]
    pub x11_override: Vec<Window>,
}

/// 某个输出的「渲染视图」：只含归属于它的窗口。
///
/// Smithay 的 `Space` 没有「元素属于哪个输出」的概念，渲染时只看矩形是否
/// 与输出相交。scroll 的行会滚到输出边界，直接渲染全局 `Space` 会把窗口的
/// 越界部分画到邻屏；而如果为了避免这一点把跨边界的窗口整个 unmap，本输出
/// 上本来该可见的那部分也会一起消失（表现就是「focus 左边窗口时右边的窗口
/// 不见了」）。所以多输出时按 `Shell` 里的归属过滤，邻屏什么都不画。
///
/// 单输出时过滤结果与全局 `Space` 完全相同，直接借用即可，不必每帧新建。
/// 临时 `Space` 在销毁前必须 `unmap_output`：`map_output` 会把位置写进输出
/// 的 data_map（按 Space id 索引），不清理的话每帧都会留下一条。
pub enum RenderSpace<'a> {
    /// 单输出：直接用合成器的全局空间（生命周期跟随 `State`）。
    Shared(&'a Space<Window>),
    /// 多输出：过滤后的临时空间，销毁时要摘掉输出位置。
    Filtered {
        space: Space<Window>,
        output: Output,
    },
}

impl RenderSpace<'_> {
    pub fn space(&self) -> &Space<Window> {
        match self {
            Self::Shared(space) => space,
            Self::Filtered { space, .. } => space,
        }
    }
}

impl Drop for RenderSpace<'_> {
    fn drop(&mut self) {
        if let Self::Filtered { space, output } = self {
            space.unmap_output(output);
        }
    }
}

/// 指针命中结果：最深的 surface、它在全局坐标里的位置，以及命中的窗口。
pub struct SurfaceHit {
    pub surface: WlSurface,
    pub location: Point<f64, Logical>,
    /// 命中普通窗口时给出窗口；layer-shell 表面没有窗口。
    pub window: Option<Window>,
}

impl State {
    pub fn new(
        event_loop: &mut EventLoop<'static, Self>,
        display: Display<Self>,
        config: Config,
        config_path: PathBuf,
    ) -> Self {
        let display_handle = display.handle();

        let compositor_state = CompositorState::new::<Self>(&display_handle);
        let xdg_shell_state = XdgShellState::new::<Self>(&display_handle);
        let shm_state = ShmState::new::<Self>(&display_handle, vec![]);
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&display_handle);
        let data_device_state = DataDeviceState::new::<Self>(&display_handle);
        let primary_selection_state = PrimarySelectionState::new::<Self>(&display_handle);
        // 不限制客户端，桌面会话里的剪贴板管理器需要同时访问普通选区和主选区。
        let data_control_state = DataControlState::new::<Self, _>(
            &display_handle,
            Some(&primary_selection_state),
            |_| true,
        );
        let xdg_decoration_state = XdgDecorationState::new::<Self>(&display_handle);
        let xdg_activation_state = XdgActivationState::new::<Self>(&display_handle);
        let layer_shell_state = WlrLayerShellState::new::<Self>(&display_handle);
        let viewporter_state = ViewporterState::new::<Self>(&display_handle);
        let presentation_state = PresentationState::new::<Self>(&display_handle, CLOCK_MONOTONIC);
        // dmabuf 的 global 要等后端渲染器就绪后才能注册，所以状态在这里先建。
        let dmabuf_state = DmabufState::new();
        let fractional_scale_state = FractionalScaleManagerState::new::<Self>(&display_handle);
        #[cfg(feature = "xwayland")]
        let xwayland_shell_state = XWaylandShellState::new::<Self>(&display_handle);
        #[cfg(feature = "xwayland")]
        let xwayland_keyboard_grab_state = XWaylandKeyboardGrabState::new::<Self>(&display_handle);
        // IME：text-input-v3 给客户端（fcitx5/ibus 通过它把预编辑文本送进来），
        // input-method-v2 给输入法进程。两者必须一起注册，Smithay 会在键盘焦点
        // 切换时自动同步 text-input 的 enter/leave。
        TextInputManagerState::new::<Self>(&display_handle);
        InputMethodManagerState::new::<Self, _>(&display_handle, |_client| true);
        // 输入法的兜底通道：不支持 text-input-v3 的客户端（部分终端/游戏）
        // 由 fcitx5 通过虚拟键盘注入按键。
        VirtualKeyboardManagerState::new::<Self, _>(&display_handle, |_client| true);
        // 截图/录屏：grim 依赖的 wlr-screencopy。
        super::screencopy::init(&display_handle);

        let mut seat_state = SeatState::new();
        let mut seat: Seat<Self> = seat_state.new_wl_seat(&display_handle, "r0wm");
        let keyboard = &config.input.keyboard;
        seat.add_keyboard(
            XkbConfig {
                rules: &keyboard.rules,
                model: &keyboard.model,
                layout: &keyboard.layout,
                variant: &keyboard.variant,
                options: (!keyboard.options.is_empty()).then(|| keyboard.options.clone()),
            },
            keyboard.repeat_delay,
            keyboard.repeat_rate,
        )
        .expect("键盘配置非法（检查 input.keyboard.xkb）");
        seat.add_pointer();

        let socket_name = Self::init_wayland_listener(display, event_loop);
        let loop_signal = event_loop.get_signal();

        #[cfg(feature = "xwayland")]
        let xdisplay = super::xwayland::start(event_loop, &display_handle);

        let ipc = match IpcServer::start(event_loop, &socket_name.to_string_lossy()) {
            Ok(server) => {
                tracing::info!(path = %server.path().display(), "IPC 就绪");
                Some(server)
            }
            Err(err) => {
                tracing::warn!("IPC 启动失败，继续无 IPC 运行：{err:#}");
                None
            }
        };

        let binds = Binds::from_config(&config);
        let shell = Shell::new(
            config.layout.default.into(),
            Fraction::new(config.layout.default_width),
        );
        let runner = Runner::new(config.general.runner_config());

        // 通知服务跑在独立线程；快照通过 calloop channel 回到渲染线程。
        // 没有 bar 就没有显示位置，基线同样只在 `showbar` 时启动通知。
        let (notify_sender, notify_receiver) = calloop::channel::channel::<Snapshot>();
        let notify = if config.general.show_notifications && config.general.bar_enabled {
            notify::start_service(notify_sender, config.general.notification_timeout)
        } else {
            None
        };
        if let Err(err) = event_loop
            .handle()
            .insert_source(notify_receiver, |event, _, state| {
                if let calloop::channel::Event::Msg(snapshot) = event {
                    state.apply_notify_snapshot(snapshot);
                }
            })
        {
            tracing::warn!("通知事件源注册失败：{err}");
        }

        // 托盘同样在独立线程里跑 D-Bus；没有 bar 就没有显示位置。
        let (tray_sender, tray_receiver) = calloop::channel::channel::<TraySnapshot>();
        let tray = if config.general.show_systray && config.general.bar_enabled {
            crate::systray::start(tray_sender, 48)
        } else {
            None
        };
        if let Err(err) = event_loop
            .handle()
            .insert_source(tray_receiver, |event, _, state| {
                if let calloop::channel::Event::Msg(snapshot) = event {
                    state.apply_tray_snapshot(snapshot);
                }
            })
        {
            tracing::warn!("托盘事件源注册失败：{err}");
        }
        // 字体栈只建这一次；多套 FontSystem 会把字体文件反复映射进内存。
        let fonts = Fonts::shared();
        let tray_popup = TrayPopup::new(&config.general, fonts.clone());

        if let Some(command) = config.general.status_command.as_deref() {
            super::init_status_command(event_loop, command);
        }

        Self {
            start_time: Instant::now(),
            socket_name,
            display_handle,
            loop_signal,
            config,
            config_path,
            binds,
            fonts,
            ipc,
            space: Space::default(),
            shell,
            output: None,
            outputs: Vec::new(),
            bars: HashMap::new(),
            work_areas: HashMap::new(),
            status_text: Arc::from(""),
            notify,
            notify_snapshot: Snapshot::default(),
            notify_view: None,
            notify_view_at: 0,
            notify_offset: 0,
            notify_pick: None,
            notify_pick_id: None,
            notify_shown: None,
            notify_wheel: 0.0,
            tray,
            tray_snapshot: TraySnapshot::default(),
            tray_popup,
            runner,
            runner_windows: Vec::new(),
            runner_icon_cache: HashMap::new(),
            status_scroll: 0.0,
            work_area: Rect::default(),
            cascade: 0,
            pointer_location: Point::from((0.0, 0.0)),
            keyboard_modifiers: ModifiersState::default(),
            cursor_status: CursorImageStatus::default_named(),
            pointer_element: PointerElement::new(),
            layer_keyboard_focus: None,
            virtual_keyboard_keymap: None,
            configured_keymap: None,
            needs_redraw: true,
            redraw_serial: 1,
            monitors_active: true,
            #[cfg(feature = "winit")]
            winit_data: None,
            #[cfg(feature = "udev")]
            udev_data: None,
            compositor_state,
            xdg_shell_state,
            shm_state,
            output_manager_state,
            seat_state,
            data_device_state,
            primary_selection_state,
            data_control_state,
            popups: PopupManager::default(),
            seat,
            xdg_decoration_state,
            xdg_activation_state,
            layer_shell_state,
            viewporter_state,
            presentation_state,
            dmabuf_state,
            dmabuf_global: None,
            fractional_scale_state,
            #[cfg(feature = "xwayland")]
            xwayland_shell_state,
            #[cfg(feature = "xwayland")]
            xwayland_keyboard_grab_state,
            #[cfg(feature = "xwayland")]
            xwm: None,
            #[cfg(feature = "xwayland")]
            xdisplay,
            #[cfg(feature = "xwayland")]
            x11_override: Vec::new(),
        }
    }

    /// 监听客户端连接，并把 `Display` 挂进事件循环。
    fn init_wayland_listener(display: Display<Self>, event_loop: &mut EventLoop<Self>) -> OsString {
        let listening_socket = ListeningSocketSource::new_auto().expect("创建 Wayland 套接字失败");
        let socket_name = listening_socket.socket_name().to_os_string();

        let loop_handle = event_loop.handle();
        loop_handle
            .insert_source(listening_socket, move |client_stream, _, state| {
                if let Err(err) = state
                    .display_handle
                    .insert_client(client_stream, Arc::new(ClientState::default()))
                {
                    tracing::warn!("接入客户端失败：{err}");
                }
            })
            .expect("注册套接字事件源失败");

        loop_handle
            .insert_source(
                Generic::new(display, Interest::READ, Mode::Level),
                |_, display, state| {
                    // SAFETY: display 由本作用域持有，且在事件循环存活期间不会被 drop。
                    unsafe {
                        if let Err(err) = display.get_mut().dispatch_clients(state) {
                            tracing::error!("分发客户端事件失败：{err}");
                        }
                    }
                    Ok(PostAction::Continue)
                },
            )
            .expect("注册 Display 事件源失败");

        socket_name
    }
}

/// 每个客户端一份的附加数据。
#[derive(Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

/// 两个逻辑矩形的交集；没有交集时宽高为 0。
/// 配置里的 `transform "90"` / `"flipped-180"` → Smithay 的 [`Transform`]。
pub(crate) fn parse_transform(value: &str) -> Option<Transform> {
    match value.trim().to_ascii_lowercase().as_str() {
        "normal" | "0" => Some(Transform::Normal),
        "90" => Some(Transform::_90),
        "180" => Some(Transform::_180),
        "270" => Some(Transform::_270),
        "flipped" => Some(Transform::Flipped),
        "flipped-90" => Some(Transform::Flipped90),
        "flipped-180" => Some(Transform::Flipped180),
        "flipped-270" => Some(Transform::Flipped270),
        _ => None,
    }
}

pub(crate) fn intersect(a: Rect, b: Rect) -> Rect {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.width).min(b.x + b.width);
    let y1 = (a.y + a.height).min(b.y + b.height);
    Rect {
        x: x0,
        y: y0,
        width: (x1 - x0).max(0),
        height: (y1 - y0).max(0),
    }
}

/// 把窗口的起点或终点吸到 `edge`；只有比已知距离更近才生效。
pub(crate) fn magnet_edge(pos: i32, size: i32, edge: i32, dist: &mut i32, to: &mut i32) {
    let start = (edge - pos).abs();
    if start < *dist {
        *dist = start;
        *to = edge;
    }
    let end = (edge - (pos + size)).abs();
    if end < *dist {
        *dist = end;
        *to = edge - size;
    }
}

#[cfg(test)]
mod snap_tests {
    use super::{Rect, intersect, magnet_edge};

    #[test]
    fn intersect_keeps_overlap() {
        let a = Rect {
            x: 0,
            y: 20,
            width: 100,
            height: 80,
        };
        let b = Rect {
            x: 10,
            y: 0,
            width: 60,
            height: 60,
        };
        assert_eq!(
            intersect(a, b),
            Rect {
                x: 10,
                y: 20,
                width: 60,
                height: 40
            }
        );
    }

    #[test]
    fn intersect_without_overlap_is_empty() {
        let a = Rect {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        };
        let b = Rect {
            x: 20,
            y: 20,
            width: 10,
            height: 10,
        };
        let out = intersect(a, b);
        assert_eq!((out.width, out.height), (0, 0));
    }

    #[test]
    fn magnet_edge_snaps_start_and_end() {
        let (mut dist, mut to) = (10, 0);
        magnet_edge(3, 50, 0, &mut dist, &mut to);
        assert_eq!(to, 0, "起点贴左边缘");

        let (mut dist, mut to) = (10, 0);
        magnet_edge(45, 50, 100, &mut dist, &mut to);
        assert_eq!(to, 50, "终点贴右边缘");

        let (mut dist, mut to) = (5, 7);
        magnet_edge(50, 50, 0, &mut dist, &mut to);
        assert_eq!((dist, to), (5, 7), "距离太远不吸附");
    }
}
