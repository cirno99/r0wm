//! 焦点相关的状态同步：标题/尺寸协商、焦点兜底与 X11 几何同步。

use super::state::State;

use smithay::desktop::Window;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::ResizeEdge;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{IsAlive, Logical, Point, SERIAL_COUNTER, Serial};
use smithay::wayland::shell::wlr_layer::KeyboardInteractivity;

#[cfg(feature = "xwayland")]
use smithay::utils::Rectangle;

use crate::layout::{Rect, ResizeEdges};
use crate::shell::{self, Layer, WindowId};

use super::focus::KeyboardFocusTarget;

impl State {
    /// 更新窗口标题缓存，并在真的变化时推 `title` 事件。
    pub fn set_window_title(&mut self, id: WindowId, title: Option<String>) {
        let Some(entry) = self.shell.find_mut(id) else {
            return;
        };
        if entry.title == title {
            return;
        }
        entry.title = title.clone();
        if let Some(ipc) = self.ipc.as_mut() {
            ipc.publish_title(id.get(), title.as_deref().unwrap_or(""));
        }
    }

    /// 更新窗口 app_id 缓存（查询用；不发事件）。
    pub fn set_window_app_id(&mut self, id: WindowId, app_id: Option<String>) {
        if let Some(entry) = self.shell.find_mut(id) {
            entry.app_id = app_id;
        }
    }

    /// 给平铺窗口发送尺寸 configure；尺寸没变就不打扰客户端。
    pub(crate) fn request_tiled_size(
        &mut self,
        id: WindowId,
        window: &Window,
        rect: Rect,
        configured_size: Option<(i32, i32)>,
    ) {
        let size = (rect.width.max(1), rect.height.max(1));
        #[cfg(feature = "xwayland")]
        if let Some(surface) = window.x11_surface() {
            if !surface.is_override_redirect() {
                let location = self.space.element_location(window).unwrap_or_default();
                let target = Rectangle::new(location, smithay::utils::Size::from(size));
                if surface.last_configure() != target {
                    if let Err(err) = surface.configure(target) {
                        tracing::warn!(%id, "配置 X11 窗口失败：{err}");
                    } else {
                        tracing::debug!(%id, width = size.0, height = size.1, "X11 configure");
                    }
                }
            }
            if let Some(entry) = self.shell.find_mut(id) {
                entry.configured_size = Some(size);
            }
            return;
        }
        if configured_size == Some(size) {
            return;
        }
        let Some(toplevel) = window.toplevel() else {
            return;
        };

        toplevel.with_pending_state(|state| {
            state.size = Some(size.into());
        });
        toplevel.send_pending_configure();
        tracing::debug!(%id, width = size.0, height = size.1, "平铺 configure");

        if let Some(entry) = self.shell.find_mut(id) {
            entry.configured_size = Some(size);
        }
    }

    /// 交互缩放平铺窗口：交给布局改比例，随后整轮重排。
    ///
    /// 只对平铺/浮动层生效；全屏窗口不响应缩放。
    pub fn resize_tiled_window(
        &mut self,
        id: WindowId,
        edges: ResizeEdge,
        dx: f64,
        dy: f64,
    ) -> bool {
        let edges = ResizeEdges {
            left: matches!(
                edges,
                ResizeEdge::Left | ResizeEdge::TopLeft | ResizeEdge::BottomLeft
            ),
            right: matches!(
                edges,
                ResizeEdge::Right | ResizeEdge::TopRight | ResizeEdge::BottomRight
            ),
            top: matches!(
                edges,
                ResizeEdge::Top | ResizeEdge::TopLeft | ResizeEdge::TopRight
            ),
            bottom: matches!(
                edges,
                ResizeEdge::Bottom | ResizeEdge::BottomLeft | ResizeEdge::BottomRight
            ),
        };
        let Some(entry) = self.shell.find(id) else {
            return false;
        };
        if entry.layer != Layer::Tiled {
            return false;
        }
        let work = self
            .work_areas
            .get(&entry.output)
            .copied()
            .unwrap_or(self.work_area);
        if !self.shell.resize_tiled(id, work, edges, dx, dy) {
            return false;
        }
        self.arrange();
        true
    }

    /// 把浮动/全屏 X11 窗口的实际位置同步给 X 服务器。
    #[cfg(feature = "xwayland")]
    pub fn sync_x11_geometry(&self, window: &Window, rect: Rectangle<i32, Logical>) {
        let Some(surface) = window.x11_surface() else {
            return;
        };
        if surface.is_override_redirect() || surface.last_configure() == rect {
            return;
        }
        if let Err(err) = surface.configure(rect) {
            tracing::warn!("配置 X11 窗口失败：{err}");
        }
    }

    /// 当前焦点不可见时挑一个兜底窗口。
    pub(crate) fn ensure_focus(&mut self, output: &str, visible: u32) -> Option<WindowId> {
        // 当前焦点只要在它自己的输出上仍然可见就保留。多输出下「动作输出」
        // 和「键盘焦点所在输出」可以不同：指针移到空屏不代表要把键盘抢走。
        if let Some(id) = self.shell.focus()
            && self.shell.find(id).is_some_and(|entry| {
                shell::tag_visible(
                    entry.tags,
                    entry.sticky,
                    self.shell.visible_tags(&entry.output),
                )
            })
        {
            return Some(id);
        }

        match self.shell.fallback_focus(output, visible) {
            Some(id) => {
                self.shell.set_focus(id);
                Some(id)
            }
            None => {
                let keep = self.shell.focus().filter(|id| {
                    self.shell.find(*id).is_some_and(|entry| {
                        shell::tag_visible(
                            entry.tags,
                            entry.sticky,
                            self.shell.visible_tags(&entry.output),
                        )
                    })
                });
                if keep.is_none() {
                    self.shell.clear_focus();
                }
                keep
            }
        }
    }

    /// 把键盘/指针焦点、激活态与层序落到某个窗口上；`None` 表示清空焦点。
    pub fn apply_focus(&mut self, id: Option<WindowId>, serial: Serial) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };

        // layer-shell 持有独占键盘（锁屏、菜单）时，窗口焦点变化不能把键盘抢回来。
        let layer_owns_keyboard = self
            .layer_keyboard_focus
            .as_ref()
            .is_some_and(|surface| surface.alive());

        let window = id.and_then(|id| self.shell.window(id).cloned());
        let Some(window) = window else {
            if !layer_owns_keyboard {
                keyboard.set_focus(self, None::<KeyboardFocusTarget>, serial);
            }
            return;
        };

        #[cfg(feature = "xwayland")]
        let focus = window
            .x11_surface()
            .cloned()
            .map(|surface| KeyboardFocusTarget::X11(Box::new(surface)))
            .or_else(|| {
                window
                    .toplevel()
                    .map(|toplevel| KeyboardFocusTarget::Wayland(toplevel.wl_surface().clone()))
            });
        #[cfg(not(feature = "xwayland"))]
        let focus = window
            .toplevel()
            .map(|toplevel| KeyboardFocusTarget::Wayland(toplevel.wl_surface().clone()));

        if !layer_owns_keyboard {
            keyboard.set_focus(self, focus, serial);
        }

        // 激活态由 compositor 负责，否则客户端会一直画成未聚焦。
        for other in self.space.elements() {
            let activated = other == &window;
            other.set_activated(activated);
            if let Some(toplevel) = other.toplevel() {
                toplevel.send_pending_configure();
            }
        }
    }

    /// 让 layer-shell surface 独占键盘焦点（锁屏、菜单、输入法）。
    pub fn focus_layer_surface(&mut self, surface: WlSurface) {
        let serial = SERIAL_COUNTER.next_serial();
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.set_focus(
                self,
                Some(KeyboardFocusTarget::Wayland(surface.clone())),
                serial,
            );
        }
        self.layer_keyboard_focus = Some(surface);
    }

    /// layer 消失或鼠标点击到别处后，把键盘还给当前窗口。
    pub fn release_layer_focus(&mut self) {
        if self.layer_keyboard_focus.take().is_none() {
            return;
        }
        let id = self.shell.focus();
        self.apply_focus(id, SERIAL_COUNTER.next_serial());
    }

    /// 指针下要求「点击才给键盘」的 layer（`OnDemand`）。
    pub fn on_demand_layer_under(&self, pos: Point<f64, Logical>) -> Option<WlSurface> {
        use smithay::desktop::WindowSurfaceType;
        use smithay::wayland::shell::wlr_layer::Layer as WlrLayer;

        let output = self.output_at(pos)?;
        let origin = self.space.output_geometry(&output)?.loc.to_f64();
        let map = smithay::desktop::layer_map_for_output(&output);
        for layer in map.layers().rev() {
            // 只有窗口之上的 layer 能拿键盘；壁纸/底栏不参与。
            if !matches!(layer.layer(), WlrLayer::Overlay | WlrLayer::Top) {
                continue;
            }
            let Some(geometry) = map.layer_geometry(layer) else {
                continue;
            };
            if !geometry.to_f64().contains(pos - origin) {
                continue;
            }
            if layer
                .surface_under(pos - origin - geometry.loc.to_f64(), WindowSurfaceType::ALL)
                .is_none()
            {
                continue;
            }
            if layer
                .layer_surface()
                .with_cached_state(|state| state.keyboard_interactivity)
                == KeyboardInteractivity::OnDemand
            {
                return Some(layer.wl_surface().clone());
            }
            return None;
        }
        None
    }
}
