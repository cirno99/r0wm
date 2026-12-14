//! 窗口生命周期与重排：映射/隐藏、层与 tag、目标矩形、焦点落地。

use super::state::State;

use smithay::desktop::Window;
use smithay::output::Output;
use smithay::utils::{Logical, Point, Rectangle, SERIAL_COUNTER};

use crate::layout::Rect;
use crate::shell::{self, Layer, WindowId};

use super::state::magnet_edge;

impl State {
    /// 请求客户端关闭窗口（基线 `client_send_close`）。
    pub fn close_window(&mut self, id: WindowId) {
        if let Some(window) = self.shell.window(id) {
            if let Some(toplevel) = window.toplevel() {
                toplevel.send_close();
            }
            #[cfg(feature = "xwayland")]
            if let Some(surface) = window.x11_surface()
                && let Err(err) = surface.close()
            {
                tracing::warn!("关闭 X11 窗口失败：{err}");
            }
        }
    }

    /// 把窗口放到浮动层的初始位置：工作区居中 + 级联偏移。
    pub fn place_floating(&mut self, id: WindowId) {
        let Some(window) = self.shell.window(id).cloned() else {
            return;
        };
        let size = window.geometry().size;
        if size.w <= 0 || size.h <= 0 {
            return;
        }

        let output = self
            .shell
            .find(id)
            .map(|entry| entry.output.clone())
            .unwrap_or_default();
        let area = self
            .work_areas
            .get(&output)
            .copied()
            .unwrap_or_else(|| self.focused_work_area());
        let width = size.w.min(area.width);
        let height = size.h.min(area.height);

        // 级联：每新开一个窗口右移 32 px，走完 5 步回到原点。
        let step = self.cascade % 5;
        self.cascade = self.cascade.wrapping_add(1);
        let shift = step * 32;

        let x = area.x + (area.width - width) / 2 + shift;
        let y = area.y + (area.height - height).max(0) / 2 + shift;

        self.space.map_element(window.clone(), (x, y), false);
        #[cfg(feature = "xwayland")]
        self.sync_x11_geometry(
            &window,
            Rectangle::new((x, y).into(), smithay::utils::Size::from((width, height))),
        );
        if let Some(entry) = self.shell.find_mut(id) {
            entry.placed = true;
            entry.floating_loc = Some((x, y));
        }
        tracing::info!(%id, x, y, width, height, "浮动窗口就位");
    }

    /// 新窗口的默认层、tag 与输出：平铺到当前输出的当前行。
    pub fn default_placement(&self) -> (Layer, u32, String) {
        let output = self
            .output
            .as_ref()
            .map(|output| output.name())
            .or_else(|| self.outputs.first().map(|output| output.name()))
            .unwrap_or_default();
        (Layer::Tiled, self.shell.focused_tag(&output), output)
    }

    /// 把窗口转为浮动层并保留当前屏幕位置，返回左上角。
    ///
    /// 从 tiled 转 floating 时 `floating_loc` 还是空的，必须先记下原位置，
    /// 否则紧接着的 `arrange` 会把窗口丢到工作区原点。
    pub fn float_window(&mut self, id: WindowId) -> Option<Point<i32, Logical>> {
        let window = self.shell.window(id)?.clone();
        let layer = self.shell.find(id)?.layer;
        let location = self
            .space
            .element_location(&window)
            .or_else(|| self.space.element_geometry(&window).map(|geo| geo.loc))?;

        if layer == Layer::Tiled {
            self.shell.set_layer(id, Layer::Floating);
            if let Some(entry) = self.shell.find_mut(id) {
                entry.floating_loc = Some((location.x, location.y));
            }
            self.arrange();
        }
        Some(location)
    }

    /// 浮动窗口移动吸附：贴到工作区边缘与相邻浮动窗口的边缘。
    ///
    /// `snap` 是最大距离（px，0 关闭）。返回吸附后的左上角。
    pub fn snap_floating(
        &self,
        window: &Window,
        rect: Rectangle<i32, Logical>,
        snap: i32,
    ) -> Point<i32, Logical> {
        let (mut dx, mut dy) = (snap + 1, snap + 1);
        let (mut x, mut y) = (rect.loc.x, rect.loc.y);
        let area = self
            .shell
            .id_of_window(window)
            .and_then(|id| self.shell.find(id))
            .and_then(|entry| self.work_areas.get(&entry.output).copied())
            .unwrap_or_else(|| self.focused_work_area());

        magnet_edge(rect.loc.x, rect.size.w, area.x, &mut dx, &mut x);
        magnet_edge(
            rect.loc.x,
            rect.size.w,
            area.x + area.width,
            &mut dx,
            &mut x,
        );
        magnet_edge(rect.loc.y, rect.size.h, area.y, &mut dy, &mut y);
        magnet_edge(
            rect.loc.y,
            rect.size.h,
            area.y + area.height,
            &mut dy,
            &mut y,
        );

        let output = self
            .shell
            .id_of_window(window)
            .and_then(|id| self.shell.find(id))
            .map(|entry| entry.output.clone())
            .unwrap_or_default();
        let visible = self.shell.visible_tags(&output);
        for other in self.space.elements() {
            if other == window {
                continue;
            }
            let Some(id) = self.shell.id_of_window(other) else {
                continue;
            };
            let Some(entry) = self.shell.find(id) else {
                continue;
            };
            if entry.output != output
                || entry.layer == Layer::Tiled
                || !shell::tag_visible(entry.tags, entry.sticky, visible)
            {
                continue;
            }
            let Some(geometry) = self.space.element_geometry(other) else {
                continue;
            };
            if rect.loc.y < geometry.loc.y + geometry.size.h
                && geometry.loc.y < rect.loc.y + rect.size.h
            {
                magnet_edge(rect.loc.x, rect.size.w, geometry.loc.x, &mut dx, &mut x);
                magnet_edge(
                    rect.loc.x,
                    rect.size.w,
                    geometry.loc.x + geometry.size.w,
                    &mut dx,
                    &mut x,
                );
            }
            if rect.loc.x < geometry.loc.x + geometry.size.w
                && geometry.loc.x < rect.loc.x + rect.size.w
            {
                magnet_edge(rect.loc.y, rect.size.h, geometry.loc.y, &mut dy, &mut y);
                magnet_edge(
                    rect.loc.y,
                    rect.size.h,
                    geometry.loc.y + geometry.size.h,
                    &mut dy,
                    &mut y,
                );
            }
        }

        Point::from((x, y))
    }

    // ---- 平铺布局 ----

    /// 重排所有窗口：算目标矩形、映射/隐藏、给平铺窗口发 configure，最后修焦点。
    pub fn arrange(&mut self) {
        if self.outputs.is_empty() {
            return;
        }

        // 先快照，后面要同时可变借用 space 与 shell。
        struct Entry {
            id: WindowId,
            window: Window,
            output: String,
            layer: Layer,
            tags: u32,
            sticky: bool,
            floating_loc: Option<(i32, i32)>,
            configured_size: Option<(i32, i32)>,
        }
        let mut entries: Vec<Entry> = self
            .shell
            .iter()
            .map(|entry| Entry {
                id: entry.id,
                window: entry.window.clone(),
                output: entry.output.clone(),
                layer: entry.layer,
                tags: entry.tags,
                sticky: entry.sticky,
                floating_loc: entry.floating_loc,
                configured_size: entry.configured_size,
            })
            .collect();

        // 先平铺层，后浮动/全屏层：同为 z=0 时后映射的在上，保证浮动窗口不被平铺窗口盖住。
        entries.sort_by_key(|entry| if entry.layer == Layer::Tiled { 0 } else { 1 });
        let mut sticky: Vec<Window> = Vec::new();
        let outputs: Vec<Output> = self.outputs.clone();

        for output in &outputs {
            let name = output.name();
            let Some(area) = self.work_areas.get(&name).copied().or_else(|| {
                self.space.output_geometry(output).map(|geo| Rect {
                    x: geo.loc.x,
                    y: geo.loc.y,
                    width: geo.size.w,
                    height: geo.size.h,
                })
            }) else {
                continue;
            };
            let full_area = self.space.output_geometry(output).map_or(area, |geo| Rect {
                x: geo.loc.x,
                y: geo.loc.y,
                width: geo.size.w,
                height: geo.size.h,
            });
            // 先让布局层更新 scroll 偏移，再产出目标矩形。
            self.shell.relayout(&name, area);
            let targets: std::collections::HashMap<WindowId, Rect> = self
                .shell
                .arrange_targets(&name, area)
                .into_iter()
                .collect();
            let visible = self.shell.visible_tags(&name);

            for entry in entries.iter().filter(|entry| entry.output == name) {
                if !shell::tag_visible(entry.tags, entry.sticky, visible) {
                    self.space.unmap_elem(&entry.window);
                    continue;
                }

                match entry.layer {
                    Layer::Tiled => match targets.get(&entry.id) {
                        // scroll 的行会一直向两侧延伸。完全滚出本输出工作区的列
                        // 从 Space 里摘掉；但跨在输出边界上的列必须保留——它在
                        // 本输出上还有可见部分。邻屏由渲染层的
                        // `State::render_space_for_output` 按归属过滤掉，不会画过去。
                        Some(rect) if rect.overlaps(area) => {
                            let content = Rect {
                                x: rect.x,
                                y: rect.y,
                                width: rect.width.max(1),
                                height: rect.height.max(1),
                            };
                            self.space.map_element(
                                entry.window.clone(),
                                (content.x, content.y),
                                false,
                            );
                            self.request_tiled_size(
                                entry.id,
                                &entry.window,
                                content,
                                entry.configured_size,
                            );
                        }
                        // 可见 tag 里但没有几何（例如正在换层），或整个目标矩形
                        // 都在本输出工作区外：先隐藏。
                        _ => self.space.unmap_elem(&entry.window),
                    },
                    Layer::Floating => {
                        let (x, y) = entry.floating_loc.unwrap_or((area.x, area.y));
                        if entry.sticky {
                            sticky.push(entry.window.clone());
                        }
                        self.space.map_element(entry.window.clone(), (x, y), false);
                        #[cfg(feature = "xwayland")]
                        {
                            let size = entry.window.geometry().size;
                            self.sync_x11_geometry(
                                &entry.window,
                                Rectangle::new((x, y).into(), size),
                            );
                        }
                    }
                    Layer::Fullscreen => {
                        // 全屏窗口占满整个输出，bar 在此期间隐藏。
                        let (x, y) = entry.floating_loc.unwrap_or((full_area.x, full_area.y));
                        if entry.sticky {
                            sticky.push(entry.window.clone());
                        }
                        self.space.map_element(entry.window.clone(), (x, y), false);
                        self.request_tiled_size(
                            entry.id,
                            &entry.window,
                            Rect {
                                x,
                                y,
                                width: full_area.width.max(1),
                                height: full_area.height.max(1),
                            },
                            entry.configured_size,
                        );
                    }
                }
            }
        }

        // 键盘焦点仍然只有一个；动作作用于当前输出。
        let focused_output = self
            .output
            .as_ref()
            .map(|output| output.name())
            .or_else(|| self.outputs.first().map(|output| output.name()));
        let visible = focused_output
            .as_deref()
            .map(|output| self.shell.visible_tags(output))
            .unwrap_or(1);
        let focus = focused_output
            .as_deref()
            .and_then(|output| self.ensure_focus(output, visible));

        if let Some(id) = focus
            && self
                .shell
                .find(id)
                .is_some_and(|entry| entry.layer != Layer::Tiled)
            && let Some(window) = self.shell.window(id).cloned()
        {
            self.space.raise_element(&window, false);
        }
        // sticky 浮动窗口永远置顶，连全屏窗口也压住。
        for window in sticky {
            self.space.raise_element(&window, false);
        }
        self.apply_focus(focus, SERIAL_COUNTER.next_serial());
        self.publish_events();
        self.request_redraw();
    }

    /// 标记「画面需要重画」。后端会在事件循环空闲时统一出帧，
    /// 同一轮里多次标记只会画一次。
    pub fn request_redraw(&mut self) {
        self.needs_redraw = true;
        self.redraw_serial = self.redraw_serial.wrapping_add(1);
    }

    /// 取走重绘请求；返回 `true` 表示这一轮该画了。
    pub fn take_redraw_request(&mut self) -> bool {
        std::mem::replace(&mut self.needs_redraw, false)
    }

    /// 广播 IPC 状态事件；没有订阅者时只做几次比较。
    fn publish_events(&mut self) {
        if self.ipc.is_none() {
            return;
        }
        let output = self.output_name();
        let focus = self.shell.focus().map(WindowId::get);
        let tags = self.shell.visible_tags(&output);
        let layout = self
            .shell
            .layout_of(&output, self.shell.focused_tag(&output))
            .name()
            .to_string();
        if let Some(ipc) = self.ipc.as_mut() {
            ipc.publish(&output, focus, tags, &layout);
        }
    }

    /// 当前输出快照；没有输出时返回 `None`。
    pub fn output_event(&self) -> Option<crate::ipc::Event> {
        let output = self.output.as_ref()?;
        let mode = output.current_mode();
        Some(crate::ipc::Event::Output {
            output: output.name(),
            width: mode.map(|mode| mode.size.w).unwrap_or(0),
            height: mode.map(|mode| mode.size.h).unwrap_or(0),
            refresh: mode.map(|mode| mode.refresh).unwrap_or(0),
            scale: output.current_scale().fractional_scale(),
            work_x: self.work_area.x,
            work_y: self.work_area.y,
            work_width: self.work_area.width,
            work_height: self.work_area.height,
        })
    }

    /// 输出变化只在有 IPC 时算快照，没有订阅者时连比较都不做。
    pub(crate) fn publish_output_event(&mut self) {
        if self.ipc.is_none() {
            return;
        }
        let Some(event) = self.output_event() else {
            return;
        };
        if let Some(ipc) = self.ipc.as_mut() {
            ipc.publish_output(event);
        }
    }
}
