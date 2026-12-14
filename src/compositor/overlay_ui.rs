//! 合成器自绘叠层的交互：通知、命令提示与托盘快照。

use super::state::State;

use std::sync::Arc;

use smithay::input::keyboard::{Keysym, ModifiersState};
use smithay::utils::{Logical, Point};

use crate::notify::Snapshot;
use crate::runner::{Key as RunnerKey, Outcome as RunnerOutcome};
use crate::systray::Snapshot as TraySnapshot;
use crate::ui::bar::{NotifyView, RunnerCandidate, RunnerView};
use crate::ui::icon::Icon;

impl State {
    // ---- 通知 ----

    /// 单调毫秒，与通知服务线程同一基准（进程启动）。
    pub(crate) fn now_ms(&self) -> u64 {
        self.start_time.elapsed().as_millis() as u64
    }

    /// 通知服务推来新快照：维护浏览/选择器的生命周期。
    pub fn apply_notify_snapshot(&mut self, snapshot: Snapshot) {
        let old_live = self.notify_snapshot.current.as_ref().map(|item| item.id);
        let new_live = snapshot.current.as_ref().map(|item| item.id);
        // 实时通知换了，历史浏览结束（基线 notifyshown）。
        if old_live != new_live {
            self.notify_view = None;
            self.close_notify_picker();
        }
        // 正在浏览的条目被删掉了。
        if let Some(id) = self.notify_view
            && !snapshot.history.iter().any(|item| item.id == id)
            && new_live != Some(id)
        {
            self.notify_view = None;
        }
        // 选择器所属的通知不在了，或者动作没了。
        if let Some(id) = self.notify_pick_id {
            let valid = snapshot
                .current
                .as_ref()
                .is_some_and(|item| item.id == id && !item.actions.is_empty());
            if !valid {
                self.close_notify_picker();
            } else if let Some(selected) = self.notify_pick
                && let Some(item) = snapshot.current.as_ref()
                && selected >= item.actions.len()
            {
                self.notify_pick = Some(item.actions.len().saturating_sub(1));
            }
        }
        self.notify_snapshot = snapshot;
        self.request_redraw();
    }

    /// 当前该显示的那条通知（实时或历史）及其历史位置。
    fn notify_item(&self) -> Option<(crate::notify::Item, Option<(usize, usize)>)> {
        if let Some(id) = self.notify_view {
            let history = &self.notify_snapshot.history;
            if let Some(index) = history.iter().position(|item| item.id == id) {
                return Some((history[index].clone(), Some((index + 1, history.len()))));
            }
        }
        self.notify_snapshot
            .current
            .clone()
            .map(|item| (item, None))
    }

    /// 组装 bar 中间区域的通知视图；没有可显示内容时为 `None`。
    pub(crate) fn notify_bar_view(&mut self) -> Option<NotifyView> {
        if !self.config.general.show_notifications {
            return None;
        }
        let now = self.now_ms();
        // 历史浏览会超时；基线用同一个 notification_timeout。
        if self.notify_view.is_some()
            && now >= self.notify_view_at + self.config.general.notification_timeout as u64 * 1000
        {
            self.notify_view = None;
        }
        let (item, history_pos) = self.notify_item()?;
        if self.notify_shown != Some(item.id) {
            self.notify_shown = Some(item.id);
            self.notify_offset = 0;
        }
        let pick = self
            .notify_pick
            .filter(|_| self.notify_pick_id == Some(item.id));
        Some(NotifyView {
            id: item.id,
            text: item.text,
            urgency: item.urgency,
            history: history_pos.is_some(),
            history_pos,
            queued: self.notify_snapshot.queued,
            left_ms: item.left_ms,
            timeout_ms: item.timeout_ms,
            actions: item.actions,
            pick,
            value: item.value,
            icon: item.icon,
            offset: self.notify_offset,
        })
    }

    // ---- 托盘 ----

    /// 托盘服务推来新快照：更新图标列表，按需弹出/更新/收起菜单。
    pub fn apply_tray_snapshot(&mut self, snapshot: TraySnapshot) {
        self.tray_snapshot = snapshot;
        match self.tray_snapshot.menu.clone() {
            Some(menu) if !menu.labels.is_empty() => {
                // 层没变就不要重置位置和悬停。
                if self.tray_popup.labels() != menu.labels.as_slice() {
                    let output = self.output.clone();
                    let geometry = output.as_ref().and_then(|o| self.space.output_geometry(o));
                    let scale = output
                        .as_ref()
                        .map(|o| o.current_scale().fractional_scale())
                        .unwrap_or(1.0);
                    if let Some(geometry) = geometry {
                        self.tray_popup.show(
                            menu.labels,
                            self.pointer_location,
                            geometry,
                            self.bar_height(),
                            scale,
                            0,
                        );
                    }
                }
            }
            _ => self.tray_popup.hide(),
        }
        self.refresh_bar();
    }

    /// 左键点击第 `index` 个托盘图标：调用客户端的 `Activate`。
    pub fn tray_activate(&self, index: usize) {
        if let (Some(handle), Some(item)) = (&self.tray, self.tray_snapshot.items.get(index)) {
            handle.activate(&item.busname);
        }
    }

    /// 右键点击第 `index` 个托盘图标：拉取它的 dbusmenu。
    pub fn tray_menu(&self, index: usize) {
        if let (Some(handle), Some(item)) = (&self.tray, self.tray_snapshot.items.get(index)) {
            handle.open_menu(&item.busname);
        }
    }

    /// 托盘菜单正在显示时截图指针事件。
    pub fn tray_popup_active(&self) -> bool {
        self.tray_popup.active()
    }

    /// 菜单里悬停行变化；返回是否重画。
    pub fn tray_popup_motion(&mut self, pos: Point<f64, Logical>) -> bool {
        self.tray_popup.motion(pos)
    }

    /// 点击菜单：行内选中，行外取消（基线 `traypopup_click`）。
    pub fn tray_popup_click(&mut self, pos: Point<f64, Logical>) {
        if !self.tray_popup.active() {
            return;
        }
        let row = self.tray_popup.row_at(pos);
        self.tray_popup.hide();
        if let Some(handle) = &self.tray {
            handle.pick(row.map(|row| row as i32).unwrap_or(-1));
        }
    }

    /// 收起菜单（Escape 或点外）。
    pub fn tray_popup_dismiss(&mut self) {
        if !self.tray_popup.active() {
            return;
        }
        self.tray_popup.hide();
        if let Some(handle) = &self.tray {
            handle.pick(-1);
        }
    }

    // ---- 命令提示（runner） ----

    /// 打开/收起提示。打开前按焦点栈与 tag 刷新候选来源。
    pub fn runner_toggle(&mut self) {
        if self.runner.active() {
            self.runner.close();
        } else {
            self.runner_sync();
            self.runner.open();
        }
        self.refresh_bar();
    }

    /// 把焦点栈（最近使用在前）与 tag 名推给 runner。
    fn runner_sync(&mut self) {
        let mut windows = Vec::new();
        self.runner_windows.clear();
        for id in self.shell.focus_ids() {
            let Some(entry) = self.shell.find(id) else {
                continue;
            };
            let app = entry.app_id.clone().unwrap_or_default();
            let title = entry.title.clone().unwrap_or_default();
            let label = if title.is_empty() || title == app {
                app
            } else if app.is_empty() {
                title
            } else {
                format!("{app}: {title}")
            };
            if label.is_empty() {
                continue;
            }
            self.runner_windows.push(id);
            windows.push(label);
        }
        self.runner.set_windows(windows);
        self.runner
            .set_tags((1..=9).map(|tag| tag.to_string()).collect());
    }

    /// 提示独占键盘时把按键交给它；返回是否消费了本次按键。
    pub fn runner_key(&mut self, sym: Keysym, mods: &ModifiersState) -> bool {
        use smithay::input::keyboard::keysyms;

        let key = match sym.raw() {
            keysyms::KEY_Escape => RunnerKey::Escape,
            keysyms::KEY_Return | keysyms::KEY_KP_Enter => RunnerKey::Enter,
            keysyms::KEY_Tab => RunnerKey::Tab,
            keysyms::KEY_ISO_Left_Tab => RunnerKey::BackTab,
            keysyms::KEY_BackSpace => RunnerKey::Backspace,
            keysyms::KEY_Delete | keysyms::KEY_KP_Delete => RunnerKey::Delete,
            keysyms::KEY_Left | keysyms::KEY_KP_Left => RunnerKey::Left,
            keysyms::KEY_Right | keysyms::KEY_KP_Right => RunnerKey::Right,
            keysyms::KEY_Up | keysyms::KEY_KP_Up => RunnerKey::Up,
            keysyms::KEY_Down | keysyms::KEY_KP_Down => RunnerKey::Down,
            keysyms::KEY_Home | keysyms::KEY_KP_Home => RunnerKey::Home,
            keysyms::KEY_End | keysyms::KEY_KP_End => RunnerKey::End,
            _ => match sym.key_char() {
                Some(ch) => RunnerKey::Char(ch),
                None => return false,
            },
        };
        let outcome = self.runner.key(key, mods.ctrl, mods.shift);
        self.runner_apply(outcome);
        self.refresh_bar();
        true
    }

    /// 执行提示给出的结局（基线 `runnerenter` 的 switch）。
    fn runner_apply(&mut self, outcome: RunnerOutcome) {
        match outcome {
            RunnerOutcome::Continue => {}
            RunnerOutcome::Close => self.runner.close(),
            RunnerOutcome::Exec { cmd, term } => {
                let general = &self.config.general;
                let terminal = term.then_some(general.runner_terminal.as_str());
                // 只有配了额外目录时才给子进程换 PATH（基线同样只在此时改）。
                let path = if general.runner_paths.is_empty() {
                    None
                } else {
                    Some(
                        crate::runner::apps::search_paths(&general.runner_paths)
                            .iter()
                            .map(|dir| dir.to_string_lossy().into_owned())
                            .collect::<Vec<_>>()
                            .join(":"),
                    )
                };
                super::actions::spawn_line(&general.runner_shell, &cmd, terminal, path.as_deref());
            }
            RunnerOutcome::FocusWindow(index) => {
                self.runner_focus(index);
            }
            RunnerOutcome::ViewTag(index) => {
                let mask = 1u32 << index.min(31);
                self.execute(crate::action::Action::View(mask));
            }
            RunnerOutcome::Open(target) => super::actions::spawn_open(&target),
            RunnerOutcome::Search(query) => {
                let base = self.config.general.runner_search_url.clone();
                super::actions::spawn_open(&crate::runner::search_url(&base, &query));
            }
        }
    }

    /// 切到候选窗口所在的 tag 并聚焦（基线 `activateclient`）。
    fn runner_focus(&mut self, index: usize) {
        let Some(id) = self.runner_windows.get(index).copied() else {
            return;
        };
        let Some(entry) = self.shell.find(id) else {
            return;
        };
        let tags = entry.tags;
        let output = entry.output.clone();
        self.focus_output(&output);
        if tags & self.shell.visible_tags(&output) == 0 {
            self.shell.set_visible_tags(&output, tags);
        }
        self.shell.set_focus(id);
        self.after_focus_change();
        self.warp_pointer_to_window(id);
    }

    /// 输出就绪时立刻重画 bar（没有输出时下一帧会自然刷新）。
    pub(crate) fn refresh_bar(&mut self) {
        let outputs = self.outputs.clone();
        for output in &outputs {
            self.update_bar(output);
        }
        self.request_redraw();
    }

    /// 提示打开时的呈现快照。
    pub(crate) fn runner_view(&mut self) -> Option<RunnerView> {
        if !self.runner.active() {
            return None;
        }
        let config = self.runner.config();
        let per = config.max_candidates.max(1);
        let placeholder = config.placeholder.clone();
        let mode = self.config.general.runner_icons;
        let selected = self.runner.selected();
        let start = self.runner.page_start();
        let total = self.runner.candidates().len();
        let has_icons = self.runner.has_icons();
        // 先把名字抄出来，再按需要读图标缓存：runner 的借用不能和 `&mut self` 重叠。
        let page: Vec<(String, Option<String>)> = (start..total.min(start + per))
            .filter_map(|index| {
                let label = self.runner.candidate(index)?.to_owned();
                let icon = if mode != crate::config::RunnerIcons::None
                    && (mode == crate::config::RunnerIcons::All || index == selected)
                {
                    self.runner.icon(index).map(str::to_owned)
                } else {
                    None
                };
                Some((label, icon))
            })
            .collect();
        let candidates: Vec<RunnerCandidate> = page
            .into_iter()
            .map(|(label, icon)| RunnerCandidate {
                label,
                icon: icon.and_then(|name| self.runner_icon(&name)),
            })
            .collect();
        let query = self.runner.query().to_owned();
        let completion = self
            .runner
            .suggest()
            .and_then(|suggest| suggest.strip_prefix(query.as_str()))
            .filter(|tail| !tail.is_empty())
            .map(str::to_owned);
        let calc = if completion.is_none() {
            self.runner.calc_text()
        } else {
            None
        };
        Some(RunnerView {
            text: self.runner.buf().to_string(),
            cursor: self.runner.cursor(),
            placeholder,
            completion,
            calc,
            candidates,
            selected: selected.saturating_sub(start),
            has_icons,
        })
    }

    /// 按名字取 runner 候选图标；`None` 也缓存，避免反复去主题目录里找。
    fn runner_icon(&mut self, name: &str) -> Option<Arc<Icon>> {
        if let Some(icon) = self.runner_icon_cache.get(name) {
            return icon.clone();
        }
        let icon = crate::ui::icon::load_named(name, None, crate::notify::ICON_SIZE as u32);
        self.runner_icon_cache.insert(name.to_owned(), icon.clone());
        icon
    }

    /// 打开通知：先尽量聚焦发送者的窗口，再触发 `default` 动作。
    pub fn notify_open(&mut self) {
        if !self.config.general.show_notifications {
            return;
        }
        self.close_notify_picker();
        let Some((item, history)) = self.notify_item() else {
            return;
        };
        self.focus_notify_app(&item);
        if history.is_some() {
            self.notify_view = None;
            return;
        }
        let token = self.activation_token();
        if let Some(handle) = self.notify.as_ref() {
            handle.invoke(token);
        }
    }

    /// 从 bar 上点通知正文：选择器开着时先关掉它（基线 `notifyopen`）。
    pub fn notify_open_click(&mut self) {
        if self.notify_pick.is_some() {
            self.close_notify_picker();
            return;
        }
        self.notify_open();
    }

    /// 关掉当前通知；浏览历史时删掉这一条并挪到下一条。
    pub fn notify_dismiss(&mut self) {
        if !self.config.general.show_notifications {
            return;
        }
        if self.notify_pick.is_some() {
            self.close_notify_picker();
            return;
        }
        let Some((item, history)) = self.notify_item() else {
            return;
        };
        let Some((pos, len)) = history else {
            if let Some(handle) = self.notify.as_ref() {
                handle.dismiss();
            }
            return;
        };
        if let Some(handle) = self.notify.as_ref() {
            handle.history_remove(item.id);
        }
        // 删掉第 pos 条之后：优先看原来它后面的那条，否则看前面一条。
        let history = &self.notify_snapshot.history;
        self.notify_view = if pos < len {
            history.get(pos).map(|item| item.id)
        } else {
            history.get(pos.saturating_sub(2)).map(|item| item.id)
        };
        self.notify_view_at = self.now_ms();
    }

    /// 当前与排队的通知全部关掉。
    pub fn notify_dismiss_all(&mut self) {
        if !self.config.general.show_notifications {
            return;
        }
        self.close_notify_picker();
        self.notify_view = None;
        if let Some(handle) = self.notify.as_ref() {
            handle.dismiss_all();
        }
    }

    /// 历史里向新的一条走；在实时通知上则关掉它。
    pub fn notify_next(&mut self) {
        if !self.config.general.show_notifications {
            return;
        }
        self.close_notify_picker();
        let Some((_, history)) = self.notify_item() else {
            return;
        };
        match history {
            Some((pos, _)) if pos > 1 => {
                self.notify_view = self
                    .notify_snapshot
                    .history
                    .get(pos - 2)
                    .map(|item| item.id);
                self.notify_view_at = self.now_ms();
            }
            Some(_) => self.notify_view = None,
            None => {
                if let Some(handle) = self.notify.as_ref() {
                    handle.dismiss();
                }
            }
        }
    }

    /// 历史里向旧的一条走；已经在最旧的就只刷新浏览超时。
    pub fn notify_prev(&mut self) {
        if !self.config.general.show_notifications {
            return;
        }
        self.close_notify_picker();
        let Some((_, history)) = self.notify_item() else {
            return;
        };
        if let Some((pos, len)) = history {
            if pos < len {
                self.notify_view = self.notify_snapshot.history.get(pos).map(|item| item.id);
            }
            self.notify_view_at = self.now_ms();
        } else if let Some(item) = self.notify_snapshot.history.first() {
            // 实时通知上「向旧走」就是打开最新的一条历史。
            self.notify_view = Some(item.id);
            self.notify_view_at = self.now_ms();
        }
    }

    /// 正文翻到下一屏（基线 `notifyscroll`）。
    pub fn notify_scroll(&mut self) {
        if !self.config.general.show_notifications {
            return;
        }
        let Some((item, history)) = self.notify_item() else {
            return;
        };
        if history.is_some() {
            self.notify_view_at = self.now_ms();
        }
        let offset = self.notify_offset;
        if let Some(bar) = self.focused_bar_mut() {
            let next = bar.notify_next_page(&item.text, offset);
            self.notify_offset = next;
        }
    }

    /// 展开/收起动作选择器；打开时暂停计时。
    pub fn notify_actions(&mut self) {
        if !self.config.general.show_notifications {
            return;
        }
        if self.notify_pick.is_some() {
            self.close_notify_picker();
            return;
        }
        let Some((item, history)) = self.notify_item() else {
            return;
        };
        if history.is_some() || item.actions.is_empty() {
            return;
        }
        self.notify_view = None;
        self.notify_pick = Some(0);
        self.notify_pick_id = Some(item.id);
        if let Some(handle) = self.notify.as_ref() {
            handle.hold(true);
        }
    }

    fn close_notify_picker(&mut self) {
        if self.notify_pick.take().is_some() {
            self.notify_pick_id = None;
            if let Some(handle) = self.notify.as_ref() {
                handle.hold(false);
            }
        }
    }

    /// 选择器键盘：左右/Tab 移动，回车/空格执行，Esc 关闭，1-9 直选。
    pub fn notify_pick_key(&mut self, syms: &[Keysym]) -> bool {
        use smithay::input::keyboard::keysyms;
        let Some(selected) = self.notify_pick else {
            return false;
        };
        let Some(id) = self.notify_pick_id else {
            return false;
        };
        let Some(item) = self
            .notify_snapshot
            .current
            .as_ref()
            .filter(|item| item.id == id)
        else {
            self.close_notify_picker();
            return true;
        };
        let count = item.actions.len().max(1);
        for sym in syms {
            match sym.raw() {
                keysyms::KEY_Escape => {
                    self.close_notify_picker();
                    return true;
                }
                keysyms::KEY_Return | keysyms::KEY_KP_Enter | keysyms::KEY_space => {
                    self.notify_pick_run(selected);
                    return true;
                }
                keysyms::KEY_Left | keysyms::KEY_h | keysyms::KEY_ISO_Left_Tab => {
                    self.notify_pick = Some((selected + count - 1) % count);
                    return true;
                }
                keysyms::KEY_Right | keysyms::KEY_l | keysyms::KEY_Tab => {
                    self.notify_pick = Some((selected + 1) % count);
                    return true;
                }
                raw => {
                    let digit = keysyms::KEY_1..=keysyms::KEY_9;
                    if digit.contains(&raw) {
                        let index = (raw - keysyms::KEY_1) as usize;
                        if index < count {
                            self.notify_pick_run(index);
                        }
                        return true;
                    }
                }
            }
        }
        // 选择器开着时吞掉其余按键，避免落到客户端。
        true
    }

    /// 执行选择器里的第 `index` 个动作。
    pub fn notify_pick_run(&mut self, index: usize) {
        self.close_notify_picker();
        let token = self.activation_token();
        if let Some(handle) = self.notify.as_ref() {
            handle.action(index, token);
        }
    }

    /// 通知区的滚轮：纵向走历史，横向滚正文。
    pub fn notify_wheel(&mut self, vertical: f64, horizontal: f64) -> bool {
        if !self.config.general.show_notifications {
            return false;
        }
        if self.notify_item().is_none() {
            return false;
        }
        if horizontal != 0.0 {
            if let Some((item, history)) = self.notify_item() {
                if history.is_some() {
                    self.notify_view_at = self.now_ms();
                }
                let step = if horizontal < 0.0 { -1 } else { 1 };
                if let Some(bar) = self.focused_bar() {
                    self.notify_offset =
                        bar.notify_scroll_chars(&item.text, self.notify_offset, step);
                }
            }
            return true;
        }
        const NOTCH: f64 = 15.0;
        if (self.notify_wheel < 0.0) != (vertical < 0.0) {
            self.notify_wheel = 0.0;
        }
        self.notify_wheel += vertical;
        while self.notify_wheel >= NOTCH {
            self.notify_wheel -= NOTCH;
            self.notify_next();
        }
        while self.notify_wheel <= -NOTCH {
            self.notify_wheel += NOTCH;
            self.notify_prev();
        }
        true
    }

    /// 焦点跳到通知的发送者（app_id 或 desktop-entry 匹配，忽略大小写）。
    fn focus_notify_app(&mut self, item: &crate::notify::Item) {
        let target = self
            .shell
            .iter()
            .find(|entry| {
                let app_id = entry.app_id.as_deref().unwrap_or("");
                (!app_id.is_empty() && app_id.eq_ignore_ascii_case(&item.app))
                    || (!item.desktop.is_empty() && app_id.eq_ignore_ascii_case(&item.desktop))
            })
            .map(|entry| (entry.id, entry.tags, entry.output.clone()));
        let Some((id, tags, output)) = target else {
            return;
        };
        self.focus_output(&output);
        if tags & self.shell.visible_tags(&output) == 0 {
            self.shell.set_visible_tags(&output, tags);
        }
        self.shell.set_focus(id);
        self.after_focus_change();
        self.warp_pointer_to_window(id);
    }

    /// 给客户端一个激活令牌，让它在动作回调里能抬起自己的窗口。
    fn activation_token(&mut self) -> Option<String> {
        let (token, _) = self.xdg_activation_state.create_external_token(None);
        Some(token.as_str().to_string())
    }
}
