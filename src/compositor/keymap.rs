//! 虚拟键盘 keymap 的临时切换。

use super::state::State;

use smithay::input::keyboard::{KeymapFile, XkbConfig};
use smithay::wayland::shell::wlr_layer::KeyboardInteractivity;
use smithay::wayland::virtual_keyboard::VirtualKeyboardDevice;

use super::state::{SavedKeyboardState, VirtualKeyboardKeymap};

impl State {
    // ---- 虚拟键盘 keymap ----
    //
    // `zwp_virtual_keyboard_v1` 的键码按客户端自己的 keymap 解释。wtype 每次注入
    // 都生成一份只含所需键的极简 keymap（`maximum` 只到它用到的键码），输入法则
    // 把收到的 keymap 原样传回来。把客户端 keymap 永久装到 seat 上有两个后果：
    //   - 物理键盘的键码超出它的范围，Super 等键变成 NoSymbol，所有 `Mod+...`
    //     绑定静默失效（实测 `wtype -M ctrl -M alt -M shift r` 之后就是这样）；
    //   - 每个有键盘焦点的客户端都会收到一份新 keymap，终端里的按键也会错乱。
    // 因此只在这台虚拟键盘自己发事件期间临时换上它的 keymap；物理键按下、
    // 虚拟键盘销毁或它改用 `no_keymap` 时换回配置 keymap。

    /// 换到 `device` 自己的 keymap（如果和当前生效的不一样）。
    pub fn activate_virtual_keyboard_keymap(&mut self, device: &VirtualKeyboardDevice) {
        let source = device.source();
        let Some(keymap) = device.keymap() else {
            // `no_keymap`：键码本来就是按 seat 的 keymap 生成的。
            self.restore_configured_keymap();
            return;
        };

        // 已经生效的 keymap 相同：只需记住现在由这台设备接管，避免它销毁时
        // 把另一台虚拟键盘正在用的 keymap 换走。
        if let Some(active) = &mut self.virtual_keyboard_keymap
            && active.keymap.id() == keymap.id()
        {
            active.source = source;
            return;
        }

        // 与配置 keymap 相同（fcitx5 把收到的 keymap 原样传回来）就不必换：
        // 换一次会重置布局/锁定状态，还会给每个有键盘焦点的客户端重发 keymap。
        match self.configured_keymap() {
            Some(configured) if configured.id() == keymap.id() => {
                self.restore_configured_keymap();
                return;
            }
            Some(_) => {}
            None => return,
        }

        // 第一次换上虚拟键盘 keymap 前保存状态；在多个虚拟键盘之间切换时沿用
        // 最早的那一份，也就是用户真正按出来的状态。
        let saved = match self
            .virtual_keyboard_keymap
            .as_ref()
            .map(|active| active.saved)
        {
            Some(saved) => saved,
            None => self.current_keyboard_state(),
        };

        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        if let Err(err) = keyboard.set_keymap_from_keymap_file(self, keymap.clone()) {
            tracing::warn!("虚拟键盘 keymap 应用失败：{err:?}");
            return;
        }
        self.virtual_keyboard_keymap = Some(VirtualKeyboardKeymap {
            source,
            keymap,
            saved,
        });
    }

    /// 如果 seat 上现在是虚拟键盘的 keymap，换回配置 keymap。
    ///
    /// 物理键事件和虚拟键盘销毁时都要调用；没有换过时是空操作。
    pub fn restore_configured_keymap(&mut self) {
        let Some(active) = self.virtual_keyboard_keymap.take() else {
            return;
        };
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };

        // 配置 keymap 的文本快照在换上来之前就存好了，这里直接复用，
        // 不必重新编译 xkb 配置。
        let restored = match self.configured_keymap.take() {
            Some(keymap) => match keyboard.set_keymap_from_keymap_file(self, keymap) {
                Ok(()) => true,
                Err(err) => {
                    tracing::warn!("恢复配置 keymap 失败：{err:?}");
                    false
                }
            },
            None => false,
        };
        if !restored {
            // 缓存丢了（理论上不会发生）：按配置重新编译。
            self.virtual_keyboard_keymap = Some(active);
            self.load_configured_keymap();
            return;
        }
        self.restore_keyboard_state(active.saved);
    }

    /// 配置 keymap 的文本快照（`KeymapFile` 带内容哈希，比较用 `id()`）。
    ///
    /// 只允许在没有虚拟键盘 keymap 生效时取：那时 seat 上的就是配置 keymap。
    fn configured_keymap(&mut self) -> Option<KeymapFile> {
        if let Some(keymap) = &self.configured_keymap {
            return Some(keymap.clone());
        }
        let keymap = self.seat.get_keyboard()?.keymap_file();
        self.configured_keymap = Some(keymap.clone());
        Some(keymap)
    }

    /// 按配置重新编译 keymap（缓存丢失时的兜底）。
    fn load_configured_keymap(&mut self) {
        // 借用 `config` 与把 `self` 传给 `set_xkb_config` 冲突，先拷出来。
        let config = self.config.input.keyboard.clone();
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let xkb = XkbConfig {
            rules: &config.rules,
            model: &config.model,
            layout: &config.layout,
            variant: &config.variant,
            options: (!config.options.is_empty()).then(|| config.options.clone()),
        };
        if let Err(err) = keyboard.set_xkb_config(self, xkb) {
            tracing::error!("按配置恢复 keymap 失败：{err:?}");
            return;
        }
        self.configured_keymap = None;
        let active = self.virtual_keyboard_keymap.take();
        if let Some(active) = active {
            self.restore_keyboard_state(active.saved);
        }
    }

    /// 当前键盘状态里会被换 keymap 清掉的部分。
    fn current_keyboard_state(&mut self) -> SavedKeyboardState {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return SavedKeyboardState::default();
        };
        let mods = keyboard.modifier_state();
        let layout = keyboard.with_xkb_state(self, |context| {
            context.xkb().lock().unwrap().active_layout()
        });
        SavedKeyboardState {
            layout: Some(layout),
            caps_lock: Some(mods.caps_lock),
            num_lock: Some(mods.num_lock),
        }
    }

    /// 恢复换 keymap 前的布局与 Caps/Num Lock 状态。
    fn restore_keyboard_state(&mut self, state: SavedKeyboardState) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };

        let mut mods = keyboard.modifier_state();
        let mut mods_changed = false;
        if let Some(caps_lock) = state.caps_lock
            && mods.caps_lock != caps_lock
        {
            mods.caps_lock = caps_lock;
            mods_changed = true;
        }
        if let Some(num_lock) = state.num_lock
            && mods.num_lock != num_lock
        {
            mods.num_lock = num_lock;
            mods_changed = true;
        }
        if mods_changed {
            keyboard.set_modifier_state(mods);
            // `set_modifier_state` 不会自己通知有键盘焦点的客户端。
            keyboard.advertise_modifier_state(self);
            self.keyboard_modifiers = keyboard.modifier_state();
        }

        if let Some(layout) = state.layout {
            keyboard.with_xkb_state(self, |mut context| {
                let (exists, current) = {
                    let xkb = context.xkb().lock().unwrap();
                    (xkb.layouts().any(|l| l == layout), xkb.active_layout())
                };
                if exists && current != layout {
                    context.set_layout(layout);
                }
            });
        }
    }

    /// 当前 layer 焦点是否属于 `OnDemand`（点击到别处要归还）。
    pub fn layer_focus_is_on_demand(&self) -> bool {
        let Some(focus) = self.layer_keyboard_focus.as_ref() else {
            return false;
        };
        self.outputs.iter().any(|output| {
            let map = smithay::desktop::layer_map_for_output(output);
            map.layers().any(|layer| {
                layer.wl_surface() == focus
                    && layer
                        .layer_surface()
                        .with_cached_state(|state| state.keyboard_interactivity)
                        == KeyboardInteractivity::OnDemand
            })
        })
    }
}
