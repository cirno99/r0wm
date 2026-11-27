//! StatusNotifierItem 托盘：状态机与 D-Bus 服务（对标基线 `src/systray/*`）。
//!
//! 分工与通知一致：
//!
//! - 这里（[`Snapshot`] / [`MenuItem`]）只放纯数据，不依赖 zbus，可单测；
//! - `service` 在独立线程里跑 `org.kde.StatusNotifierWatcher`，管理
//!   item 的属性查询、图标解码与 dbusmenu 菜单，把快照推回 calloop channel；
//! - bar 只负责把快照画成右端的一排图标，弹出菜单由 [`crate::ui::tray`]
//!   叠在窗口之上。
//!
//! 命名照抄基线：规范写的是 `org.freedesktop.*`，但真实客户端（
//! libayatana-appindicator、KStatusNotifierItem）用的是 `org.kde.*`。

mod service;
mod tray;

pub use service::{TrayHandle, start};
pub use tray::{
    DBUSMENU_IFACE, ItemView, MENU_ITEMS_MAX, MENU_LABEL_MAX, MenuItem, MenuView, SNI_HOST_NAME,
    SNI_HOST_PATH, SNI_IFACE, SNI_ITEM_PATH, Snapshot, format_label,
};
