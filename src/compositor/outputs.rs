//! 虚拟键盘 keymap 的临时切换。

use super::state::State;

use smithay::desktop::utils::OutputPresentationFeedback;
use smithay::output::{Output, Scale};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::wayland::compositor::with_states;
use smithay::wayland::fractional_scale::with_fractional_scale;
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind;

use crate::layout::{self, BarSpace, Rect};
use crate::shell::{self, WindowId};
use crate::ui::bar::{Bar, BarView, SystrayItem};

use super::state::{intersect, parse_transform};

impl State {
    /// 注册输出、应用配置里的 scale/transform/position，并换算工作区。
    pub fn add_output(&mut self, output: Output) {
        let name = output.name();
        let config = self
            .config
            .outputs
            .iter()
            .find(|rule| rule.name == name)
            .cloned();
        if config.as_ref().is_some_and(|rule| !rule.enabled) {
            tracing::info!(name, "配置禁用了这个输出，跳过");
            return;
        }

        let scale = config
            .as_ref()
            .and_then(|rule| rule.scale)
            .map(Scale::Fractional);
        let transform = config
            .as_ref()
            .and_then(|rule| rule.transform.as_deref())
            .and_then(parse_transform);
        let position = config
            .as_ref()
            .and_then(|rule| rule.position)
            .unwrap_or_else(|| self.auto_output_position());
        output.change_current_state(None, transform, scale, Some(position.into()));

        let _global = output.create_global::<Self>(&self.display_handle);
        self.space.map_output(&output, position);
        self.outputs.push(output.clone());
        self.shell.add_output(&name);
        self.bars.insert(
            name.clone(),
            Bar::new(&self.config.general, self.fonts.clone()),
        );
        if self.output.is_none() {
            self.output = Some(output);
        }
        self.refresh_work_area();
    }

    /// 第二个及以后的输出默认排在前一个的右边。
    fn auto_output_position(&self) -> (i32, i32) {
        let mut right = 0;
        for other in &self.outputs {
            if let Some(geo) = self.space.output_geometry(other) {
                right = right.max(geo.loc.x + geo.size.w);
            }
        }
        let x = if self.outputs.is_empty() { 0 } else { right };
        (x, 0)
    }

    /// 输出下线：摘掉它的 UI 与布局状态，把窗口迁到剩下的输出。
    pub fn remove_output(&mut self, output: &Output) {
        let name = output.name();
        self.outputs.retain(|candidate| candidate != output);
        self.bars.remove(&name);
        self.work_areas.remove(&name);
        self.shell.remove_output(&name);
        self.space.unmap_output(output);

        if let Some(next) = self.outputs.first().map(|output| output.name()) {
            let ids: Vec<WindowId> = self
                .shell
                .iter()
                .filter(|entry| entry.output == name)
                .map(|entry| entry.id)
                .collect();
            for id in ids {
                self.shell.move_to_output(id, &next);
            }
            if self.output.as_ref() == Some(output) {
                self.output = self.outputs.first().cloned();
            }
            self.refresh_work_area();
        } else {
            self.output = None;
            self.work_area = Rect::default();
        }
        self.space.refresh();
    }

    /// 热重载后把新的 output 规则作用到已连接输出（模式变更仍需重新插拔）。
    pub fn reapply_output_config(&mut self) {
        let outputs: Vec<Output> = self.outputs.clone();
        for output in outputs {
            let Some(rule) = self
                .config
                .outputs
                .iter()
                .find(|rule| rule.name == output.name())
                .cloned()
            else {
                continue;
            };
            let scale = rule.scale.map(Scale::Fractional);
            let transform = rule.transform.as_deref().and_then(parse_transform);
            let position = rule.position;
            output.change_current_state(None, transform, scale, position.map(Into::into));
            if let Some(position) = position {
                self.space.map_output(&output, position);
            }
        }
        self.refresh_work_area();
    }

    /// 输出尺寸/缩放/位置变化后重新计算工作区。
    pub fn refresh_work_area(&mut self) {
        let names: Vec<String> = self.outputs.iter().map(|output| output.name()).collect();
        let mut changed = false;
        for name in names {
            let Some(output) = self
                .outputs
                .iter()
                .find(|output| output.name() == name)
                .cloned()
            else {
                continue;
            };
            let Some(geo) = self.space.output_geometry(&output) else {
                continue;
            };
            let output_rect = Rect {
                x: geo.loc.x,
                y: geo.loc.y,
                width: geo.size.w,
                height: geo.size.h,
            };
            // 每块输出的 bar 都占工作区；副屏不再整屏给窗口。
            let bar = self
                .bars
                .get(&name)
                .map(|bar| BarSpace {
                    height: bar.height(),
                    at_top: bar.at_top(),
                })
                .unwrap_or_default();
            let mut work = layout::work_area(output_rect, bar);
            {
                let mut map = smithay::desktop::layer_map_for_output(&output);
                map.arrange();
                let zone = map.non_exclusive_zone();
                if zone.size.w > 0 && zone.size.h > 0 {
                    let zone = Rect {
                        x: geo.loc.x + zone.loc.x,
                        y: geo.loc.y + zone.loc.y,
                        width: zone.size.w,
                        height: zone.size.h,
                    };
                    work = intersect(work, zone);
                }
            }
            if self.work_areas.get(&name) != Some(&work) {
                changed = true;
                self.work_areas.insert(name.clone(), work);
            }
            if self.output.as_ref().is_some_and(|out| out.name() == name) {
                self.work_area = work;
            }
        }

        if changed {
            self.arrange();
        }
        self.refresh_surface_scales();
        self.publish_output_event();
    }

    /// 指定输出的 bar。
    pub fn bar_for(&self, output: &Output) -> Option<&Bar> {
        self.bars.get(&output.name())
    }

    /// 当前焦点输出的 bar；没有输出时 `None`。
    pub fn focused_bar(&self) -> Option<&Bar> {
        self.output
            .as_ref()
            .and_then(|output| self.bars.get(&output.name()))
    }

    /// 当前焦点输出的 bar（可变）。
    pub fn focused_bar_mut(&mut self) -> Option<&mut Bar> {
        let name = self.output.as_ref().map(|output| output.name())?;
        self.bars.get_mut(&name)
    }

    /// 当前焦点输出的 bar 高度；通知/菜单排版用。
    /// bar 被全屏或手动隐藏时按 0 处理。
    pub fn bar_height(&self) -> i32 {
        let name = self.focused_output_name();
        if !self.bar_visible(&name) {
            return 0;
        }
        self.focused_bar().map(Bar::height).unwrap_or(0)
    }

    /// 切换动作/键盘焦点到某个输出。
    pub fn focus_output(&mut self, output: &str) {
        if let Some(next) = self
            .outputs
            .iter()
            .find(|candidate| candidate.name() == output)
            .cloned()
        {
            let changed = self
                .output
                .as_ref()
                .map(|current| current.name())
                .is_none_or(|current| current != output);
            self.work_area = self
                .work_areas
                .get(output)
                .copied()
                .unwrap_or(self.work_area);
            self.output = Some(next);
            // 键盘焦点换屏时指针也要跟过去；指针自己move过来的不会触发（已在目标屏上）。
            if changed {
                self.warp_pointer_to_output(output);
            }
        }
    }

    /// 当前焦点输出的名字；没有输出时是空串。
    pub fn focused_output_name(&self) -> String {
        self.output
            .as_ref()
            .map(|output| output.name())
            .or_else(|| self.outputs.first().map(|output| output.name()))
            .unwrap_or_default()
    }

    /// 兼容单输出调用点：当前焦点输出的工作区。
    pub fn focused_work_area(&self) -> Rect {
        self.output
            .as_ref()
            .and_then(|output| self.work_areas.get(&output.name()).copied())
            .unwrap_or(self.work_area)
    }

    /// 把输出的当前分数缩放告诉某个 surface（若它建了 wp_fractional_scale_v1）。
    pub fn send_fractional_scale(&self, surface: &WlSurface) {
        let output = self
            .output_for_surface(surface)
            .or_else(|| self.output.clone());
        let Some(output) = output else {
            return;
        };
        let scale = output.current_scale().fractional_scale();
        with_states(surface, |states| {
            with_fractional_scale(states, |data| data.set_preferred_scale(scale));
        });
    }

    fn output_for_surface(&self, surface: &WlSurface) -> Option<Output> {
        let id = self.shell.id_of_surface(surface)?;
        let entry = self.shell.find(id)?;
        self.outputs
            .iter()
            .find(|output| output.name() == entry.output)
            .cloned()
    }

    /// 输出缩放变化后，把新的 preferred_scale 发给所有已映射的顶层与 layer。
    pub fn refresh_surface_scales(&self) {
        for window in self.space.elements() {
            if let Some(toplevel) = window.toplevel() {
                self.send_fractional_scale(toplevel.wl_surface());
            }
        }
        for output in &self.outputs {
            let scale = output.current_scale().fractional_scale();
            let map = smithay::desktop::layer_map_for_output(output);
            for layer in map.layers() {
                let surface = layer.wl_surface();
                with_states(surface, |states| {
                    with_fractional_scale(states, |data| data.set_preferred_scale(scale));
                });
            }
        }
    }

    /// 收集这一帧的呈现回执（窗口 + layer-shell 顶层），交给后端在 vblank 后回给客户端。
    pub fn collect_presentation_feedback(&self, output: &Output) -> OutputPresentationFeedback {
        let mut feedback = OutputPresentationFeedback::new(output);
        let name = output.name();

        for window in self.space.elements() {
            // 只给在这一帧里真的画到本输出的窗口回执；用归属判定避免
            // 每帧每个窗口都 `outputs_for_element` 分配一个 Vec。
            if !self.window_belongs_to(window, &name) {
                continue;
            }
            window.take_presentation_feedback(
                &mut feedback,
                |_, _| Some(output.clone()),
                |_, _| Kind::Vsync,
            );
        }

        {
            let map = smithay::desktop::layer_map_for_output(output);
            for layer in map.layers() {
                layer.take_presentation_feedback(
                    &mut feedback,
                    |_, _| Some(output.clone()),
                    |_, _| Kind::Vsync,
                );
            }
        }

        feedback
    }

    /// 用最新状态刷新 bar；内容没变时不做任何事。
    pub fn update_bar(&mut self, output: &Output) {
        let Some(geo) = self.space.output_geometry(output) else {
            return;
        };
        let name = output.name();
        // 全屏 / 手动隐藏时不画 bar：不必排版，也不必留位图。
        if !self.bar_visible(&name) {
            return;
        }
        let scale = output.current_scale().fractional_scale();
        let logical = geo.size;
        let visible = self.shell.visible_tags(&name);
        let occupied = self.shell.iter().fold(0u32, |acc, entry| {
            if entry.output == name {
                acc | entry.tags
            } else {
                acc
            }
        });
        let focused_tags = self
            .shell
            .focus()
            .and_then(|id| self.shell.find(id))
            .filter(|entry| entry.output == name)
            .map(|entry| entry.tags)
            .unwrap_or(0);
        let layout = self
            .shell
            .layout_of(&name, self.shell.focused_tag(&name))
            .name()
            .to_string();
        // 标题始终画在 bar 正中间；每窗口标题条已经移除。
        // 多输出时取该输出上最近使用且可见的窗口。
        let title = self
            .shell
            .focus_order()
            .into_iter()
            .find_map(|id| {
                let entry = self.shell.find(id)?;
                (entry.output == name && shell::tag_visible(entry.tags, entry.sticky, visible))
                    .then(|| {
                        entry
                            .title
                            .clone()
                            .or_else(|| entry.app_id.clone())
                            .unwrap_or_default()
                    })
            })
            .unwrap_or_default();

        // 通知与命令提示只画在焦点输出的 bar 上，避免多屏重复。
        let focused = self
            .output
            .as_ref()
            .is_some_and(|output| output.name() == name);
        let notify = focused.then(|| self.notify_bar_view()).flatten();
        let runner = focused.then(|| self.runner_view()).flatten();

        let view = BarView {
            width: logical.w,
            scale,
            visible_tags: visible,
            occupied_tags: occupied,
            focused_tags,
            layout,
            title,
            status: self.status_text.clone(),
            notify,
            runner,
            systray: self
                .tray_snapshot
                .items
                .iter()
                .map(|item| SystrayItem {
                    appid: item.appid.clone(),
                    icon: item.icon.clone(),
                })
                .collect(),
        };
        if let Some(bar) = self.bars.get_mut(&name) {
            bar.update(view);
        }
    }
}
