//! 几何与命中测试：输出/窗口/layer 的坐标、叠层顺序与指针命中。

use super::state::State;

use smithay::desktop::{PopupManager, Space, Window};
use smithay::output::Output;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, Rectangle, Size};

use crate::shell::{self, Layer};
use crate::ui::bar::BarHit;

use super::actions::spawn_shell;

use super::state::{RenderSpace, SurfaceHit};

impl State {
    /// 全局坐标是否落在某个输出的 bar 上；返回 bar 内的命中段。
    pub fn bar_hit(&self, pos: Point<f64, Logical>) -> Option<BarHit> {
        let (name, local) = self.bar_local(pos)?;
        self.bars.get(&name).and_then(|bar| bar.hit(local))
    }

    /// 全局坐标是否落在 bar 条带内（不论具体是哪一段）。
    pub fn bar_contains(&self, pos: Point<f64, Logical>) -> bool {
        self.bar_local(pos).is_some()
    }

    /// 某个输出当前是否有全屏窗口；有则 bar 隐藏、工作区按整屏算。
    pub fn fullscreen_active(&self, output: &str) -> bool {
        let visible = self.shell.visible_tags(output);
        self.shell.iter().any(|entry| {
            entry.output == output
                && entry.layer == Layer::Fullscreen
                && shell::tag_visible(entry.tags, entry.sticky, visible)
        })
    }

    /// bar 是否应该显示/接收输入：每块输出都有 bar，全屏窗口覆盖或手动隐藏时不显示。
    pub fn bar_visible(&self, output: &str) -> bool {
        !self.fullscreen_active(output) && self.bars.get(output).is_some_and(|bar| bar.enabled())
    }

    /// 把全局坐标换算成「输出名 + bar 内逻辑坐标」；不在任何 bar 上就是 `None`。
    fn bar_local(&self, pos: Point<f64, Logical>) -> Option<(String, Point<f64, Logical>)> {
        for output in &self.outputs {
            let name = output.name();
            if !self.bar_visible(&name) {
                continue;
            }
            let Some(bar) = self.bars.get(&name) else {
                continue;
            };
            if !bar.enabled() || bar.height() <= 0 {
                continue;
            }
            let Some(geo) = self.space.output_geometry(output) else {
                continue;
            };
            let bar_y = if bar.at_top() {
                geo.loc.y
            } else {
                geo.loc.y + geo.size.h - bar.height()
            };
            let band = Rectangle::new(
                Point::from((geo.loc.x, bar_y)),
                Size::from((geo.size.w, bar.height())),
            );
            if band.to_f64().contains(pos) {
                return Some((name, pos - band.loc.to_f64()));
            }
        }
        None
    }

    /// 状态文本的点击命令：命中可点击片段就交给 `/bin/sh -c` 执行。
    pub fn status_click(&mut self, pos: Point<f64, Logical>, button: u8) -> bool {
        let Some((name, local)) = self.bar_local(pos) else {
            return false;
        };
        let Some(command) = self
            .bars
            .get(&name)
            .and_then(|bar| bar.status_command(local, button))
            .map(str::to_owned)
        else {
            return false;
        };
        spawn_shell(&command);
        true
    }

    /// 状态文本的滚轮命令：按基线的一个「刻度」15 累积，攒够一次执行一次。
    pub fn status_scroll(&mut self, pos: Point<f64, Logical>, delta: f64) -> bool {
        if delta == 0.0 {
            return false;
        }
        let Some((name, local)) = self.bar_local(pos) else {
            return false;
        };
        // 基线：滚轮上 = 按钮 4，滚轮下 = 按钮 5。
        let button = if delta < 0.0 { 4 } else { 5 };
        let Some(command) = self
            .bars
            .get(&name)
            .and_then(|bar| bar.status_command(local, button))
            .map(str::to_owned)
        else {
            return false;
        };
        // 换方向时丢掉半格，免得来回滚一次就触发。
        if (self.status_scroll < 0.0) != (delta < 0.0) {
            self.status_scroll = 0.0;
        }
        self.status_scroll += delta;
        const NOTCH: f64 = 15.0;
        let mut fired = false;
        while self.status_scroll >= NOTCH {
            self.status_scroll -= NOTCH;
            spawn_shell(&command);
            fired = true;
        }
        while self.status_scroll <= -NOTCH {
            self.status_scroll += NOTCH;
            spawn_shell(&command);
            fired = true;
        }
        fired
    }

    /// 点击是否落在某个根 surface（窗口或 layer）的 popup 范围内。
    /// 客户端不请求显式 grab 的 popup（工具提示、部分菜单）也要「点外关闭」，
    /// 这是 wlroots 的隐式 grab 行为。返回 true 表示这次按下点在某个 popup 里。
    pub fn popup_contains(&self, pos: Point<f64, Logical>) -> bool {
        let roots = self.popup_roots();
        for (root, origin) in roots {
            let point = pos - origin.to_f64();
            for (popup, relative) in PopupManager::popups_for_surface(&root) {
                let geometry = popup.geometry();
                if geometry.size.w <= 0 || geometry.size.h <= 0 {
                    continue;
                }
                let rect = Rectangle::new(relative, geometry.size);
                if rect.to_f64().contains(point) {
                    return true;
                }
            }
        }
        false
    }

    /// 关掉所有 popup，返回是否真的关掉了东西。
    ///
    /// 只关顶层 popup 即可：`dismiss_popup` 会沿树把子 popup 一起 done。
    pub fn dismiss_all_popups(&mut self) -> bool {
        let mut dismissed = false;
        for (root, _) in self.popup_roots() {
            let popups: Vec<_> = PopupManager::popups_for_surface(&root)
                .map(|(popup, _)| popup)
                .collect();
            for popup in popups {
                let _ = PopupManager::dismiss_popup(&root, &popup);
                dismissed = true;
            }
        }
        dismissed
    }

    /// 所有可能有 popup 的根 surface 及其在全局坐标里的原点。
    fn popup_roots(&self) -> Vec<(WlSurface, Point<i32, Logical>)> {
        let mut roots = Vec::new();
        for window in self.space.elements() {
            let Some(toplevel) = window.toplevel() else {
                continue;
            };
            let Some(location) = self.space.element_location(window) else {
                continue;
            };
            roots.push((toplevel.wl_surface().clone(), location));
        }
        for output in &self.outputs {
            // 先克隆成局部变量再借 layer map，避免 `self` 的借用跨过迭代。
            let Some(output_geo) = self.space.output_geometry(output) else {
                continue;
            };
            let map = smithay::desktop::layer_map_for_output(output);
            for layer in map.layers() {
                let Some(geometry) = map.layer_geometry(layer) else {
                    continue;
                };
                roots.push((layer.wl_surface().clone(), output_geo.loc + geometry.loc));
            }
        }
        roots
    }

    /// 指针位置对应的输出；没有命中时退回当前焦点输出。
    pub(crate) fn output_at(&self, pos: Point<f64, Logical>) -> Option<Output> {
        self.space
            .output_under(pos)
            .next()
            .cloned()
            .or_else(|| self.output.clone())
    }

    /// 窗口归属的输出名。
    ///
    /// 平铺窗口以 `Shell` 的记录为准——scroll 行可以跨在输出边界上，只有
    /// 归属方才有权决定「本输出该显示哪一截」。
    ///
    /// 浮动/全屏窗口会随拖动跨屏，`Shell` 里的输出不会跟着变，所以按窗口
    /// 中心所在的输出归属。override-redirect 窗口根本不在 `Shell` 里，走
    /// 同一条几何判定（X11 菜单/tooltip 不会跨屏）。
    pub fn owner_output(&self, window: &Window) -> Option<String> {
        if let Some(entry) = self
            .shell
            .id_of_window(window)
            .and_then(|id| self.shell.find(id))
            && entry.layer == Layer::Tiled
        {
            return Some(entry.output.clone());
        }
        let geo = self.space.element_geometry(window)?;
        let center = geo.loc.to_f64() + geo.size.to_f64() / 2.0;
        self.space
            .output_under(center)
            .next()
            .map(|output| output.name())
    }

    /// 窗口是否归属于 `output`；判定与 [`Self::owner_output`] 一致。
    ///
    /// 热路径（每帧渲染、指针命中）只需要比较归属，不需要真的构造
    /// `String`，所以平铺窗口直接比 `Shell` 里缓存的输出名。
    pub(crate) fn window_belongs_to(&self, window: &Window, output: &str) -> bool {
        if let Some(entry) = self
            .shell
            .id_of_window(window)
            .and_then(|id| self.shell.find(id))
            && entry.layer == Layer::Tiled
        {
            return entry.output == output;
        }
        let Some(geo) = self.space.element_geometry(window) else {
            return false;
        };
        let center = geo.loc.to_f64() + geo.size.to_f64() / 2.0;
        self.space
            .output_under(center)
            .any(|candidate| candidate.name() == output)
    }

    /// 指针位置下、且归属于该位置所在输出的最上层窗口。
    ///
    /// 与 [`State::render_space_for_output`] 用同一套归属判定：跨在输出边界上
    /// 的窗口只在自己的输出上可见，邻屏的点不能命中它，否则会聚焦到一个在
    /// 那边根本看不见的窗口。
    pub fn window_under_owned(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<(Window, Point<i32, Logical>)> {
        let name = self.output_at(pos)?.name();
        self.window_under_named(pos, &name)
    }

    /// [`Self::window_under_owned`] 的已解析输出版本，供已经在热路径上
    /// 拿到输出名的地方复用，避免重复 `output_under` 与名字分配。
    fn window_under_named(
        &self,
        pos: Point<f64, Logical>,
        name: &str,
    ) -> Option<(Window, Point<i32, Logical>)> {
        use smithay::desktop::WindowSurfaceType;

        for window in self.space.elements().rev() {
            if !self.window_belongs_to(window, name) {
                continue;
            }
            let Some(location) = self.space.element_location(window) else {
                continue;
            };
            // 与 `Space::element_under` 一致：surface 的坐标相对窗口几何原点。
            let render_location = location - window.geometry().loc;
            if window
                .surface_under(pos - render_location.to_f64(), WindowSurfaceType::ALL)
                .is_some()
            {
                return Some((window.clone(), render_location));
            }
        }
        None
    }

    /// 为某个输出构建只含本输出窗口的渲染视图。
    #[must_use = "Filtered 视图在 Drop 时摘除输出映射，不应被直接丢弃"]
    pub fn render_space_for_output(&self, output: &Output) -> RenderSpace<'_> {
        let name = output.name();
        // 单输出下，只要所有窗口的中心都落在这块输出里，过滤结果就与全局
        // `Space` 完全一致：直接借用，省掉每帧新建 Space 和逐元素 map_element
        // （后者内部是线性查重）。窗口中心跑到输出外（例如浮动窗口被拖到半屏外）
        // 时仍走过滤路径，保持与多输出相同的可见性语义。
        if self.outputs.len() == 1
            && self.outputs.first() == Some(output)
            && self.space.elements().all(|window| {
                self.space.element_geometry(window).is_some_and(|geometry| {
                    let center = geometry.loc.to_f64() + geometry.size.to_f64() / 2.0;
                    self.space.output_under(center).any(|under| under == output)
                })
            })
        {
            return RenderSpace::Shared(&self.space);
        }

        let mut space = Space::default();
        if let Some(geo) = self.space.output_geometry(output) {
            space.map_output(output, geo.loc);
        }
        // 全局 Space 的插入顺序就是 z 序（后插入的在上），照抄即可。
        for window in self.space.elements() {
            if !self.window_belongs_to(window, &name) {
                continue;
            }
            if let Some(location) = self.space.element_location(window) {
                space.map_element(window.clone(), location, false);
            }
        }
        RenderSpace::Filtered {
            space,
            output: output.clone(),
        }
    }

    /// 指针下最深的 wayland surface，以及它所属的窗口和全局坐标。
    ///
    /// 焦点跟随和指针分发共用这一份结果，避免每次指针移动都把 layer 与窗口
    /// 命中测试做两遍。
    pub fn surface_hit(&self, pos: Point<f64, Logical>) -> Option<SurfaceHit> {
        use smithay::desktop::WindowSurfaceType;
        use smithay::wayland::shell::wlr_layer::Layer as WlrLayer;

        // 叠层顺序：Overlay/Top 在窗口之上，窗口居中，Bottom/Background 在窗口之下。
        // 别把壁纸（swaybg 的 Background 层）挡在窗口前面，否则指针永远进不了窗口。
        if let Some(output) = self.output_at(pos)
            && let Some(output_geo) = self.space.output_geometry(&output)
        {
            let name = output.name();
            let origin = output_geo.loc.to_f64();
            let map = smithay::desktop::layer_map_for_output(&output);
            let layer_hit = |layer: WlrLayer| {
                let surface = map.layer_under(layer, pos - origin)?;
                let location = map
                    .layer_geometry(surface)
                    .map(|geometry| geometry.loc.to_f64())
                    .unwrap_or_default();
                let (surface, point) =
                    surface.surface_under(pos - origin - location, WindowSurfaceType::ALL)?;
                Some(SurfaceHit {
                    surface,
                    location: (point.to_f64() + location + origin),
                    window: None,
                })
            };
            for layer in [WlrLayer::Overlay, WlrLayer::Top] {
                if let Some(hit) = layer_hit(layer) {
                    return Some(hit);
                }
            }
            // 窗口位于 Top 与 Bottom 层之间。
            if let Some((window, location)) = self.window_under_named(pos, &name)
                && let Some((surface, point)) =
                    window.surface_under(pos - location.to_f64(), WindowSurfaceType::ALL)
            {
                return Some(SurfaceHit {
                    surface,
                    location: (point + location).to_f64(),
                    window: Some(window),
                });
            }
            for layer in [WlrLayer::Bottom, WlrLayer::Background] {
                if let Some(hit) = layer_hit(layer) {
                    return Some(hit);
                }
            }
            return None;
        }

        self.window_under_owned(pos).and_then(|(window, location)| {
            window
                .surface_under(pos - location.to_f64(), WindowSurfaceType::ALL)
                .map(|(surface, point)| SurfaceHit {
                    surface,
                    location: (point + location).to_f64(),
                    window: Some(window),
                })
        })
    }

    /// 指针下最深的 wayland surface，以及它在全局坐标里的位置。
    pub fn surface_under(
        &self,
        pos: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        self.surface_hit(pos).map(|hit| (hit.surface, hit.location))
    }

    /// 指针是否落在窗口之上的 layer-shell 表面（bar、菜单等）。
    ///
    /// 只看 Top/Overlay：Bottom/Background（如 swaybg 壁纸）在窗口下面，
    /// 不能因为它们的 bbox 覆盖全屏就阻止窗口获得焦点/拖动。
    pub fn pointer_over_layer(&self, pos: Point<f64, Logical>) -> bool {
        use smithay::desktop::WindowSurfaceType;
        use smithay::wayland::shell::wlr_layer::Layer as WlrLayer;

        let Some(output) = self.output_at(pos) else {
            return false;
        };
        let Some(output_geo) = self.space.output_geometry(&output) else {
            return false;
        };
        let origin = output_geo.loc.to_f64();
        let map = smithay::desktop::layer_map_for_output(&output);
        map.layers().rev().any(|layer| {
            if !matches!(layer.layer(), WlrLayer::Overlay | WlrLayer::Top) {
                return false;
            }
            let location = map
                .layer_geometry(layer)
                .map(|geometry| geometry.loc.to_f64())
                .unwrap_or_default();
            layer
                .surface_under(pos - origin - location, WindowSurfaceType::ALL)
                .is_some()
        })
    }
}
